// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! A vfio-user client: the requests Firecracker sends a device server, and checks of every reply.
//!
//! Requests are sent one at a time and each waits for its reply. The client never trusts a reply
//! to be the size it expects: it reads the header, then exactly as many bytes as the header says
//! follow, so an error reply (a bare header) or a reply of the wrong size leaves the stream at a
//! message boundary. An error reply is a [`ClientError::Server`], after which the client can go on
//! being used. Anything that loses the message boundary, or a server that does not answer within
//! the timeout, is fatal: see [`ClientError::is_fatal`].
//!
//! Messages without file descriptors go out with a single `send` and come in with `recv`, the
//! only socket calls a vCPU thread makes when the guest accesses a trapped BAR.
//!
//! See <https://github.com/nutanix/libvfio-user/blob/master/docs/vfio-user.rst>.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use vfio_bindings::bindings::vfio::{
    VFIO_DEVICE_FLAGS_PCI, VFIO_DEVICE_FLAGS_RESET, VFIO_REGION_INFO_CAP_SPARSE_MMAP,
};
use vmm_sys_util::sock_ctrl_msg::ScmSocket;

use crate::logger::{debug, warn};

/// Size of the header every message starts with.
const HEADER_SIZE: usize = 16;
/// Largest message the client accepts. Region accesses are split so their replies fit.
const MAX_MESSAGE_SIZE: usize = 2 << 20;
/// Largest amount of data the client moves in one region access, unless the server asks for less.
const MAX_DATA_XFER_SIZE: usize = 1 << 20;
/// Largest region info, capabilities included, the client asks for.
const MAX_REGION_INFO_SIZE: u32 = 64 << 10;
/// Size of `struct vfio_region_info`, without capabilities.
const REGION_INFO_SIZE: u32 = 32;
/// Most region capabilities the client walks before giving up on the list.
const MAX_REGION_CAPS: usize = 64;
/// Most ioeventfds the client takes for one region.
const MAX_REGION_IO_FDS: usize = 64;
/// Most file descriptors the client accepts with one reply.
const MAX_REPLY_FDS: usize = MAX_REGION_IO_FDS;
/// Size of `struct vfio_user_region_io_fds_request`, and of the reply without sub-regions.
const REGION_IO_FDS_SIZE: usize = 16;
/// Size of `struct vfio_user_sub_region_ioeventfd`.
const SUB_REGION_IOEVENTFD_SIZE: usize = 48;
/// `VFIO_USER_IO_FD_TYPE_IOEVENTFD`, and `..._IOEVENTFD_SHADOW`, which a client may treat as a
/// plain ioeventfd.
const IO_FD_TYPE_IOEVENTFD: u32 = 0;
const IO_FD_TYPE_IOEVENTFD_SHADOW: u32 = 2;
/// The ioeventfd only fires for writes of `datamatch` (`KVM_IOEVENTFD_FLAG_DATAMATCH`).
const IO_FD_FLAG_DATAMATCH: u32 = 1 << 0;

/// Message type in the low 4 bits of the header flags.
const FLAGS_TYPE_MASK: u32 = 0xf;
const FLAGS_TYPE_COMMAND: u32 = 0;
const FLAGS_TYPE_REPLY: u32 = 1;
const FLAGS_NO_REPLY: u32 = 1 << 4;
const FLAGS_ERROR: u32 = 1 << 5;

/// `VFIO_USER_DMA_MAP` flags: the device may read and write the memory.
const DMA_MAP_READ_WRITE: u32 = 0b11;

/// vfio-user commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum Command {
    /// Protocol version and capabilities
    Version = 1,
    /// Give the server access to memory
    DmaMap = 2,
    /// Device flags and number of regions and interrupts
    DeviceGetInfo = 4,
    /// One region, with its capabilities and file descriptor
    DeviceGetRegionInfo = 5,
    /// eventfds the server wants signalled for writes to parts of a region
    DeviceGetRegionIoFds = 6,
    /// One interrupt index
    DeviceGetIrqInfo = 7,
    /// Set up interrupt signalling
    DeviceSetIrqs = 8,
    /// Read from a region
    RegionRead = 9,
    /// Write to a region
    RegionWrite = 10,
    /// Reset the device
    DeviceReset = 13,
}

/// Errors of a vfio-user request.
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum ClientError {
    /// Socket error: {0}
    Io(#[from] std::io::Error),
    /// Protocol error: {0}
    Protocol(String),
    /// The server failed the {0:?} request with errno {1}
    Server(Command, i32),
    /// The device is not a PCI device
    NotPci,
}

impl ClientError {
    /// Whether the connection is unusable after this error: the server is gone, did not answer
    /// in time, or the message boundary is lost. Only an error reply leaves it usable.
    pub fn is_fatal(&self) -> bool {
        !matches!(self, ClientError::Server(..))
    }
}

fn protocol(what: impl Into<String>) -> ClientError {
    ClientError::Protocol(what.into())
}

/// A region of the device.
#[derive(Debug, Default)]
pub struct RegionInfo {
    /// `VFIO_REGION_INFO_FLAG_*`
    pub flags: u32,
    /// Size of the region in bytes
    pub size: u64,
    /// File which maps the region, and the offset of the region in it
    pub mmap: Option<(File, u64)>,
    /// The parts of the region which can be mapped: (offset, size) pairs. Empty when the whole
    /// region can.
    pub sparse_areas: Vec<(u64, u64)>,
}

/// An eventfd the server wants signalled when the guest writes to part of a region, instead of
/// being sent the write.
#[derive(Debug)]
pub struct IoEventFd {
    /// Offset of the part in the region
    pub offset: u64,
    /// Size of the part: the width of the writes it matches
    pub size: u64,
    /// The eventfd
    pub fd: File,
    /// Only writes of this value signal the eventfd
    pub datamatch: Option<u64>,
}

/// Little-endian fields out of a message payload.
struct Fields<'a> {
    payload: &'a [u8],
    at: usize,
}

impl<'a> Fields<'a> {
    fn new(payload: &'a [u8]) -> Self {
        Fields { payload, at: 0 }
    }

    fn bytes<const N: usize>(&mut self) -> Result<[u8; N], ClientError> {
        let bytes = self
            .payload
            .get(self.at..self.at + N)
            .ok_or_else(|| protocol(format!("reply is too short: {} bytes", self.payload.len())))?;
        self.at += N;
        Ok(bytes.try_into().unwrap())
    }

    fn u16(&mut self) -> Result<u16, ClientError> {
        self.bytes().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Result<u32, ClientError> {
        self.bytes().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Result<u64, ClientError> {
        self.bytes().map(u64::from_le_bytes)
    }
}

/// Little-endian encoding of a message payload.
#[derive(Default)]
struct Payload(Vec<u8>);

impl Payload {
    fn u16(mut self, v: u16) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }

    fn u32(mut self, v: u32) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }

    fn u64(mut self, v: u64) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }

    fn bytes(mut self, v: &[u8]) -> Self {
        self.0.extend_from_slice(v);
        self
    }
}

/// A reply: its payload, and the file descriptors that came with it.
struct Reply {
    payload: Vec<u8>,
    fds: Vec<File>,
}

/// A connection to a vfio-user server.
#[derive(Debug)]
pub struct Client {
    stream: UnixStream,
    next_message_id: u16,
    /// Most file descriptors the server accepts in one message.
    max_msg_fds: usize,
    /// Most bytes moved by one region access.
    max_data_xfer_size: usize,
    device_flags: u32,
    num_regions: u32,
    num_irqs: u32,
}

impl Client {
    /// Connect to the server listening on `socket`, negotiate the protocol version and fetch the
    /// device's information. The server must answer every request within `timeout`.
    pub fn connect(socket: &Path, timeout: Duration) -> Result<Client, ClientError> {
        let stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let mut client = Client {
            stream,
            next_message_id: 0,
            max_msg_fds: 1,
            max_data_xfer_size: MAX_DATA_XFER_SIZE,
            device_flags: 0,
            num_regions: 0,
            num_irqs: 0,
        };
        client.negotiate_version()?;
        client.get_device_info()?;
        Ok(client)
    }

    /// Number of regions the device has.
    pub fn num_regions(&self) -> u32 {
        self.num_regions
    }

    /// Whether the device can be reset.
    pub fn resettable(&self) -> bool {
        self.device_flags & VFIO_DEVICE_FLAGS_RESET != 0
    }

    /// Send a request, and wait for its reply.
    fn request(
        &mut self,
        command: Command,
        payload: &[u8],
        fds: &[RawFd],
        expect_fds: bool,
    ) -> Result<Reply, ClientError> {
        let message_id = self.next_message_id;
        self.next_message_id = self.next_message_id.wrapping_add(1);

        let size = HEADER_SIZE + payload.len();
        let message = Payload::default()
            .u16(message_id)
            .u16(command as u16)
            .u32(u32::try_from(size).map_err(|_| protocol("request too large"))?)
            .u32(FLAGS_TYPE_COMMAND)
            .u32(0)
            .bytes(payload)
            .0;
        if fds.is_empty() {
            self.stream.write_all(&message)?;
        } else {
            let sent = self
                .stream
                .send_with_fds(&[message.as_slice()], fds)
                .map_err(|err| ClientError::Io(err.into()))?;
            self.stream.write_all(&message[sent..])?;
        }

        loop {
            let (header, received) = self.receive_header(expect_fds)?;
            let mut fields = Fields::new(&header);
            let (id, reply_command, size, flags, error) = (
                fields.u16()?,
                fields.u16()?,
                fields.u32()?,
                fields.u32()?,
                fields.u32()?,
            );
            let size = usize::try_from(size).unwrap_or(usize::MAX);
            if !(HEADER_SIZE..=MAX_MESSAGE_SIZE).contains(&size) {
                return Err(protocol(format!("message of {size} bytes")));
            }
            let mut payload = vec![0; size - HEADER_SIZE];
            self.stream.read_exact(&mut payload)?;

            match flags & FLAGS_TYPE_MASK {
                FLAGS_TYPE_COMMAND => {
                    // The server asking something of the client, such as DMA_READ, which it never
                    // needs: it has file descriptors for all of guest memory.
                    self.refuse(id, reply_command, flags)?;
                    continue;
                }
                FLAGS_TYPE_REPLY => {}
                other => return Err(protocol(format!("message of type {other}"))),
            }
            if id != message_id || reply_command != command as u16 {
                return Err(protocol(format!(
                    "reply {id} to command {reply_command}, expected {message_id} to {command:?}"
                )));
            }
            if flags & FLAGS_ERROR != 0 {
                return Err(ClientError::Server(
                    command,
                    i32::try_from(error).unwrap_or(i32::MAX),
                ));
            }
            return Ok(Reply {
                payload,
                fds: received,
            });
        }
    }

    /// Read the header of the next message, and the file descriptors sent with it if some are
    /// expected. Without, file descriptors are discarded by the kernel.
    fn receive_header(
        &mut self,
        expect_fds: bool,
    ) -> Result<([u8; HEADER_SIZE], Vec<File>), ClientError> {
        let mut header = [0u8; HEADER_SIZE];
        let mut files = Vec::new();
        let mut received = 0;
        if expect_fds {
            let mut fds = [-1 as RawFd; MAX_REPLY_FDS];
            let mut iov = [libc::iovec {
                iov_base: header.as_mut_ptr().cast(),
                iov_len: header.len(),
            }];
            // SAFETY: the iovec points at `header`, which outlives the call, and `fds` has room
            // for as many descriptors as its length says.
            let (n, nfds) = unsafe { self.stream.recv_with_fds(&mut iov, &mut fds) }
                .map_err(|err| ClientError::Io(err.into()))?;
            // SAFETY: the kernel just installed these descriptors in this process, and nothing
            // else owns them.
            files.extend(
                fds[..nfds]
                    .iter()
                    .map(|fd| unsafe { File::from_raw_fd(*fd) }),
            );
            if n == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
            }
            received = n;
        }
        self.stream.read_exact(&mut header[received..])?;
        Ok((header, files))
    }

    /// Answer a request from the server with an error.
    fn refuse(&mut self, id: u16, command: u16, flags: u32) -> Result<(), ClientError> {
        warn!("vfio-user: refusing command {command} from the server");
        if flags & FLAGS_NO_REPLY != 0 {
            return Ok(());
        }
        let reply = Payload::default()
            .u16(id)
            .u16(command)
            .u32(u32::try_from(HEADER_SIZE).unwrap())
            .u32(FLAGS_TYPE_REPLY | FLAGS_ERROR)
            .u32(u32::try_from(libc::ENOTSUP).unwrap())
            .0;
        self.stream.write_all(&reply)?;
        Ok(())
    }

    fn negotiate_version(&mut self) -> Result<(), ClientError> {
        let capabilities = serde_json::json!({
            "capabilities": {
                "max_msg_fds": 16,
                "max_data_xfer_size": MAX_DATA_XFER_SIZE,
            }
        })
        .to_string();
        let payload = Payload::default()
            .u16(0)
            .u16(1)
            .bytes(capabilities.as_bytes())
            .bytes(&[0])
            .0;
        let reply = self.request(Command::Version, &payload, &[], false)?;
        let mut fields = Fields::new(&reply.payload);
        let (major, minor) = (fields.u16()?, fields.u16()?);
        if major != 0 {
            return Err(protocol(format!("server speaks version {major}.{minor}")));
        }
        let json = &reply.payload[4..];
        let json = json.split(|b| *b == 0).next().unwrap_or_default();
        let caps: serde_json::Value = if json.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(json)
                .map_err(|err| protocol(format!("server capabilities: {err}")))?
        };
        let cap = |name: &str| caps["capabilities"][name].as_u64();
        // The defaults are the protocol's, for a server that does not say.
        self.max_msg_fds = cap("max_msg_fds")
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(1)
            .max(1);
        self.max_data_xfer_size = cap("max_data_xfer_size")
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(MAX_DATA_XFER_SIZE)
            .clamp(1, MAX_DATA_XFER_SIZE);
        debug!(
            "vfio-user: server version {major}.{minor}, max_msg_fds {}, max_data_xfer_size {}",
            self.max_msg_fds, self.max_data_xfer_size
        );
        Ok(())
    }

    fn get_device_info(&mut self) -> Result<(), ClientError> {
        let payload = Payload::default().u32(16).u32(0).u32(0).u32(0).0;
        let reply = self.request(Command::DeviceGetInfo, &payload, &[], false)?;
        let mut fields = Fields::new(&reply.payload);
        let (_argsz, flags, num_regions, num_irqs) =
            (fields.u32()?, fields.u32()?, fields.u32()?, fields.u32()?);
        if flags & VFIO_DEVICE_FLAGS_PCI == 0 {
            return Err(ClientError::NotPci);
        }
        self.device_flags = flags;
        self.num_regions = num_regions;
        self.num_irqs = num_irqs;
        Ok(())
    }

    /// Information about region `index`.
    pub fn region_info(&mut self, index: u32) -> Result<RegionInfo, ClientError> {
        let mut argsz = REGION_INFO_SIZE;
        let mut fd = None;
        // At most twice: once without room for capabilities, and once with as much as the server
        // asked for.
        for _ in 0..2 {
            let payload = Payload::default()
                .u32(argsz)
                .u32(0)
                .u32(index)
                .u32(0)
                .u64(0)
                .u64(0)
                .0;
            let reply = self.request(Command::DeviceGetRegionInfo, &payload, &[], true)?;
            fd = reply.fds.into_iter().next().or(fd);
            let mut fields = Fields::new(&reply.payload);
            let (reply_argsz, flags, reply_index, cap_offset, size, offset) = (
                fields.u32()?,
                fields.u32()?,
                fields.u32()?,
                fields.u32()?,
                fields.u64()?,
                fields.u64()?,
            );
            if reply_index != index {
                return Err(protocol(format!(
                    "info of region {reply_index}, not {index}"
                )));
            }
            // The server wants a larger buffer for the capabilities.
            if reply_argsz > argsz && argsz == REGION_INFO_SIZE {
                if reply_argsz > MAX_REGION_INFO_SIZE {
                    return Err(protocol(format!("region info of {reply_argsz} bytes")));
                }
                argsz = reply_argsz;
                continue;
            }
            let sparse_areas = if reply_argsz > REGION_INFO_SIZE && cap_offset != 0 {
                parse_sparse_areas(&reply.payload, cap_offset)?
            } else {
                Vec::new()
            };
            return Ok(RegionInfo {
                flags,
                size,
                mmap: fd.map(|fd| (fd, offset)),
                sparse_areas,
            });
        }
        Err(protocol("server keeps asking for a larger region info"))
    }

    /// The eventfds the server wants signalled for writes to parts of region `index`. A server
    /// which does not implement the request has none.
    pub fn region_io_fds(&mut self, index: u32) -> Result<Vec<IoEventFd>, ClientError> {
        let argsz = REGION_IO_FDS_SIZE + MAX_REGION_IO_FDS * SUB_REGION_IOEVENTFD_SIZE;
        let payload = Payload::default()
            .u32(u32::try_from(argsz).unwrap())
            .u32(0)
            .u32(index)
            .u32(0)
            .0;
        let reply = match self.request(Command::DeviceGetRegionIoFds, &payload, &[], true) {
            Err(ClientError::Server(..)) => return Ok(Vec::new()),
            reply => reply?,
        };
        let mut fields = Fields::new(&reply.payload);
        let (_argsz, _flags, reply_index, count) =
            (fields.u32()?, fields.u32()?, fields.u32()?, fields.u32()?);
        if reply_index != index {
            return Err(protocol(format!(
                "io fds of region {reply_index}, not {index}"
            )));
        }
        let count = usize::try_from(count).unwrap_or(usize::MAX);
        if count > MAX_REGION_IO_FDS {
            return Err(protocol(format!("{count} io fds for region {index}")));
        }
        let mut fds: Vec<Option<File>> = reply.fds.into_iter().map(Some).collect();
        let mut io_fds = Vec::new();
        for _ in 0..count {
            let (offset, size, fd_index, kind, flags, _shadow_fd_index, _shadow_offset, datamatch) = (
                fields.u64()?,
                fields.u64()?,
                fields.u32()?,
                fields.u32()?,
                fields.u32()?,
                fields.u32()?,
                fields.u64()?,
                fields.u64()?,
            );
            if kind != IO_FD_TYPE_IOEVENTFD && kind != IO_FD_TYPE_IOEVENTFD_SHADOW {
                warn!("vfio-user: ignoring io fd of type {kind} for region {index}");
                continue;
            }
            // Several sub-regions may share one eventfd.
            let fd = usize::try_from(fd_index)
                .ok()
                .and_then(|i| fds.get_mut(i))
                .ok_or_else(|| protocol(format!("io fd index {fd_index} out of range")))?;
            let fd = match fd {
                Some(file) => file.try_clone()?,
                None => return Err(protocol(format!("io fd index {fd_index} is gone"))),
            };
            io_fds.push(IoEventFd {
                offset,
                size,
                fd,
                datamatch: (flags & IO_FD_FLAG_DATAMATCH != 0).then_some(datamatch),
            });
        }
        // The originals are closed here; the sub-regions hold their own copies.
        fds.clear();
        Ok(io_fds)
    }

    /// Number of interrupts at interrupt index `index`.
    pub fn irq_count(&mut self, index: u32) -> Result<u32, ClientError> {
        if index >= self.num_irqs {
            return Ok(0);
        }
        let payload = Payload::default().u32(16).u32(0).u32(index).u32(0).0;
        let reply = self.request(Command::DeviceGetIrqInfo, &payload, &[], false)?;
        let mut fields = Fields::new(&reply.payload);
        let (_argsz, _flags, reply_index, count) =
            (fields.u32()?, fields.u32()?, fields.u32()?, fields.u32()?);
        if reply_index != index {
            return Err(protocol(format!("info of irq {reply_index}, not {index}")));
        }
        Ok(count)
    }

    /// Have the server signal interrupts `0..fds.len()` of index `index` by writing to `fds`,
    /// in as many messages as the server's limit on file descriptors per message requires.
    pub fn set_irqs_eventfds(
        &mut self,
        index: u32,
        flags: u32,
        fds: &[RawFd],
    ) -> Result<(), ClientError> {
        for (chunk_index, chunk) in fds.chunks(self.max_msg_fds).enumerate() {
            let start = u32::try_from(chunk_index * self.max_msg_fds)
                .map_err(|_| protocol("too many interrupts"))?;
            let count = u32::try_from(chunk.len()).unwrap();
            let payload = Payload::default()
                .u32(20)
                .u32(flags)
                .u32(index)
                .u32(start)
                .u32(count)
                .0;
            self.request(Command::DeviceSetIrqs, &payload, chunk, false)?;
        }
        Ok(())
    }

    /// Let the server read and write `size` bytes of memory at `address`, by mapping `fd` at
    /// `offset`.
    pub fn dma_map(
        &mut self,
        offset: u64,
        address: u64,
        size: u64,
        fd: RawFd,
    ) -> Result<(), ClientError> {
        let payload = Payload::default()
            .u32(32)
            .u32(DMA_MAP_READ_WRITE)
            .u64(offset)
            .u64(address)
            .u64(size)
            .0;
        self.request(Command::DmaMap, &payload, &[fd], false)?;
        Ok(())
    }

    /// Read `data.len()` bytes of region `index` at `offset`.
    pub fn region_read(
        &mut self,
        index: u32,
        offset: u64,
        data: &mut [u8],
    ) -> Result<(), ClientError> {
        let mut chunk_offset = offset;
        for chunk in data.chunks_mut(self.max_data_xfer_size) {
            let count = u32::try_from(chunk.len()).unwrap();
            let payload = Payload::default().u64(chunk_offset).u32(index).u32(count).0;
            let reply = self.request(Command::RegionRead, &payload, &[], false)?;
            check_region_reply(&reply.payload, chunk_offset, index, count)?;
            let read = &reply.payload[16..];
            if read.len() != chunk.len() {
                return Err(protocol(format!(
                    "read {} bytes, asked for {}",
                    read.len(),
                    chunk.len()
                )));
            }
            chunk.copy_from_slice(read);
            chunk_offset += u64::from(count);
        }
        Ok(())
    }

    /// Write `data` to region `index` at `offset`.
    pub fn region_write(
        &mut self,
        index: u32,
        offset: u64,
        data: &[u8],
    ) -> Result<(), ClientError> {
        let mut chunk_offset = offset;
        for chunk in data.chunks(self.max_data_xfer_size) {
            let count = u32::try_from(chunk.len()).unwrap();
            let payload = Payload::default()
                .u64(chunk_offset)
                .u32(index)
                .u32(count)
                .bytes(chunk)
                .0;
            let reply = self.request(Command::RegionWrite, &payload, &[], false)?;
            check_region_reply(&reply.payload, chunk_offset, index, count)?;
            chunk_offset += u64::from(count);
        }
        Ok(())
    }

    /// Reset the device.
    pub fn reset(&mut self) -> Result<(), ClientError> {
        self.request(Command::DeviceReset, &[], &[], false)?;
        Ok(())
    }
}

/// Check that a region access reply is about the access that was requested.
fn check_region_reply(
    payload: &[u8],
    offset: u64,
    index: u32,
    count: u32,
) -> Result<(), ClientError> {
    let mut fields = Fields::new(payload);
    let (reply_offset, reply_index, reply_count) = (fields.u64()?, fields.u32()?, fields.u32()?);
    if (reply_offset, reply_index, reply_count) != (offset, index, count) {
        return Err(protocol(format!(
            "reply to an access of {reply_count:#x} bytes at {reply_offset:#x} of region \
             {reply_index}, expected {count:#x} at {offset:#x} of {index}"
        )));
    }
    Ok(())
}

/// The sparse mmap areas in the capability list of a region info reply. Capability offsets count
/// from the start of the `vfio_region_info` structure, which `info` starts with.
fn parse_sparse_areas(info: &[u8], cap_offset: u32) -> Result<Vec<(u64, u64)>, ClientError> {
    let mut areas = Vec::new();
    let mut next = usize::try_from(cap_offset).unwrap_or(usize::MAX);
    let mut walked = 0;
    while next != 0 {
        walked += 1;
        if walked > MAX_REGION_CAPS || next < REGION_INFO_SIZE as usize {
            return Err(protocol(format!("region capability at {next}")));
        }
        let cap = info
            .get(next..)
            .ok_or_else(|| protocol(format!("region capability at {next} is past the end")))?;
        let mut fields = Fields::new(cap);
        let (id, _version, cap_next) = (fields.u16()?, fields.u16()?, fields.u32()?);
        let cap_next = usize::try_from(cap_next).unwrap_or(usize::MAX);
        if cap_next != 0 && cap_next <= next {
            return Err(protocol("region capability list does not advance"));
        }
        if u32::from(id) == VFIO_REGION_INFO_CAP_SPARSE_MMAP {
            let (nr_areas, _reserved) = (fields.u32()?, fields.u32()?);
            if usize::try_from(nr_areas).unwrap_or(usize::MAX) > cap.len() / 16 {
                return Err(protocol(format!("{nr_areas} sparse mmap areas do not fit")));
            }
            for _ in 0..nr_areas {
                areas.push((fields.u64()?, fields.u64()?));
            }
        }
        next = cap_next;
    }
    Ok(areas)
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::thread::JoinHandle;

    use vmm_sys_util::eventfd::EventFd;

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(5);

    /// A message as the scripted server sees it.
    #[derive(Debug)]
    struct Message {
        id: u16,
        command: u16,
        flags: u32,
        error: u32,
        payload: Vec<u8>,
        fds: usize,
    }

    fn read_message(stream: &mut UnixStream) -> Message {
        let mut header = [0u8; HEADER_SIZE];
        let mut fds = [0 as RawFd; 16];
        let mut iov = [libc::iovec {
            iov_base: header.as_mut_ptr().cast(),
            iov_len: header.len(),
        }];
        // SAFETY: the iovec points at `header`, which outlives the call, and `fds` has room for
        // as many descriptors as it says.
        let (n, nfds) = unsafe { stream.recv_with_fds(&mut iov, &mut fds) }.unwrap();
        stream.read_exact(&mut header[n..]).unwrap();
        for fd in &fds[..nfds] {
            // SAFETY: the descriptors were just received and are owned here.
            drop(unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(*fd) });
        }
        let mut f = Fields::new(&header);
        let (id, command, size, flags, error) = (
            f.u16().unwrap(),
            f.u16().unwrap(),
            f.u32().unwrap(),
            f.u32().unwrap(),
            f.u32().unwrap(),
        );
        let mut payload = vec![0; size as usize - HEADER_SIZE];
        stream.read_exact(&mut payload).unwrap();
        Message {
            id,
            command,
            flags,
            error,
            payload,
            fds: nfds,
        }
    }

    fn message(id: u16, command: u16, flags: u32, error: u32, payload: &[u8]) -> Vec<u8> {
        Payload::default()
            .u16(id)
            .u16(command)
            .u32(u32::try_from(HEADER_SIZE + payload.len()).unwrap())
            .u32(flags)
            .u32(error)
            .bytes(payload)
            .0
    }

    fn reply(stream: &mut UnixStream, to: &Message, payload: &[u8]) {
        let m = message(to.id, to.command, FLAGS_TYPE_REPLY, 0, payload);
        stream.write_all(&m).unwrap();
    }

    /// Answer VERSION with `capabilities` and DEVICE_GET_INFO with `device_flags`.
    fn handshake(stream: &mut UnixStream, capabilities: &str, device_flags: u32) {
        let m = read_message(stream);
        assert_eq!(m.command, Command::Version as u16);
        let mut payload = Payload::default()
            .u16(0)
            .u16(1)
            .bytes(capabilities.as_bytes())
            .0;
        payload.push(0);
        reply(stream, &m, &payload);
        let m = read_message(stream);
        assert_eq!(m.command, Command::DeviceGetInfo as u16);
        reply(
            stream,
            &m,
            &Payload::default().u32(16).u32(device_flags).u32(9).u32(5).0,
        );
    }

    const PCI: u32 = VFIO_DEVICE_FLAGS_PCI;

    /// A server that runs `script` on the one connection it accepts.
    fn scripted(
        script: impl FnOnce(&mut UnixStream) + Send + 'static,
    ) -> (PathBuf, JoinHandle<()>) {
        static SOCKETS: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "fc-vfio-user-client-{}-{}.sock",
            std::process::id(),
            SOCKETS.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            script(&mut stream);
        });
        (path, handle)
    }

    /// Answer a REGION_READ with `data`.
    fn reply_read(stream: &mut UnixStream, m: &Message, data: &[u8]) {
        let mut payload = m.payload[..16].to_vec();
        payload.extend_from_slice(data);
        reply(stream, m, &payload);
    }

    #[test]
    fn test_error_reply_leaves_the_connection_usable() {
        let (path, handle) = scripted(|s| {
            handshake(s, "{}", PCI);
            // A bare error header, the reply that used to hang the client.
            let m = read_message(s);
            let e = message(m.id, m.command, FLAGS_TYPE_REPLY | FLAGS_ERROR, 5, &[]);
            s.write_all(&e).unwrap();
            // An error reply with a payload, which must be skipped.
            let m = read_message(s);
            let e = message(m.id, m.command, FLAGS_TYPE_REPLY | FLAGS_ERROR, 16, &[7; 9]);
            s.write_all(&e).unwrap();
            let m = read_message(s);
            reply_read(s, &m, &[1, 2, 3, 4]);
        });
        let mut client = Client::connect(&path, TIMEOUT).unwrap();
        let mut data = [0u8; 4];
        let err = client.region_read(0, 0, &mut data).unwrap_err();
        assert!(
            matches!(err, ClientError::Server(Command::RegionRead, 5)),
            "{err}"
        );
        assert!(!err.is_fatal());
        let err = client.region_read(0, 0, &mut data).unwrap_err();
        assert!(
            matches!(err, ClientError::Server(Command::RegionRead, 16)),
            "{err}"
        );
        client.region_read(0, 0, &mut data).unwrap();
        assert_eq!(data, [1, 2, 3, 4]);
        handle.join().unwrap();
    }

    #[test]
    fn test_mismatched_reply_is_fatal() {
        let (path, handle) = scripted(|s| {
            handshake(s, "{}", PCI);
            let m = read_message(s);
            let wrong = Message {
                id: m.id.wrapping_add(1),
                ..m
            };
            reply_read(s, &wrong, &[0; 4]);
        });
        let mut client = Client::connect(&path, TIMEOUT).unwrap();
        let err = client.region_read(0, 0, &mut [0u8; 4]).unwrap_err();
        assert!(matches!(err, ClientError::Protocol(_)), "{err}");
        assert!(err.is_fatal());
        handle.join().unwrap();
    }

    #[test]
    fn test_server_request_is_refused() {
        let (path, handle) = scripted(|s| {
            handshake(s, "{}", PCI);
            let m = read_message(s);
            // DMA_READ from the server before it answers.
            let dma_read = Payload::default().u64(0x1000).u64(8).0;
            s.write_all(&message(77, 11, FLAGS_TYPE_COMMAND, 0, &dma_read))
                .unwrap();
            let refusal = read_message(s);
            assert_eq!((refusal.id, refusal.command), (77, 11));
            assert_eq!(refusal.flags, FLAGS_TYPE_REPLY | FLAGS_ERROR);
            assert_eq!(refusal.error, u32::try_from(libc::ENOTSUP).unwrap());
            reply_read(s, &m, &[9; 4]);
        });
        let mut client = Client::connect(&path, TIMEOUT).unwrap();
        let mut data = [0u8; 4];
        client.region_read(0, 0, &mut data).unwrap();
        assert_eq!(data, [9; 4]);
        handle.join().unwrap();
    }

    #[test]
    fn test_bad_replies_are_fatal() {
        type Bad = fn(&mut UnixStream, &Message);
        let cases: [(&str, Bad); 4] = [
            ("oversized", |s, m| {
                let mut h = message(m.id, m.command, FLAGS_TYPE_REPLY, 0, &[]);
                h[4..8].copy_from_slice(&(1u32 << 30).to_le_bytes());
                s.write_all(&h).unwrap();
            }),
            ("short data", |s, m| reply_read(s, m, &[0; 2])),
            ("wrong offset", |s, m| {
                let mut payload = m.payload[..16].to_vec();
                payload[0] ^= 1;
                payload.extend_from_slice(&[0; 4]);
                reply(s, m, &payload);
            }),
            ("unknown type", |s, m| {
                s.write_all(&message(m.id, m.command, 7, 0, &[])).unwrap();
            }),
        ];
        for (name, bad) in cases {
            let (path, handle) = scripted(move |s| {
                handshake(s, "{}", PCI);
                let m = read_message(s);
                bad(s, &m);
            });
            let mut client = Client::connect(&path, TIMEOUT).unwrap();
            let err = client.region_read(0, 0, &mut [0u8; 4]).unwrap_err();
            assert!(matches!(err, ClientError::Protocol(_)), "{name}: {err}");
            handle.join().unwrap();
        }
    }

    #[test]
    fn test_server_gone() {
        // The server hangs up right after connecting.
        let (path, handle) = scripted(|s| handshake(s, "{}", PCI));
        let mut client = Client::connect(&path, TIMEOUT).unwrap();
        handle.join().unwrap();
        let err = client.region_read(0, 0, &mut [0u8; 4]).unwrap_err();
        assert!(matches!(err, ClientError::Io(_)), "{err}");
        assert!(err.is_fatal());
    }

    #[test]
    fn test_server_too_slow() {
        let (path, handle) = scripted(|s| {
            handshake(s, "{}", PCI);
            let m = read_message(s);
            std::thread::sleep(Duration::from_millis(600));
            // Too late: the client gave up.
            let _ = s.write_all(&message(m.id, m.command, FLAGS_TYPE_REPLY, 0, &[]));
        });
        let mut client = Client::connect(&path, Duration::from_millis(200)).unwrap();
        let err = client.reset().unwrap_err();
        assert!(matches!(err, ClientError::Io(_)), "{err}");
        handle.join().unwrap();
    }

    #[test]
    fn test_connect_checks_the_device() {
        let (path, handle) = scripted(|s| {
            let m = read_message(s);
            reply(s, &m, &Payload::default().u16(1).u16(0).bytes(b"{}\0").0);
        });
        let err = Client::connect(&path, TIMEOUT).unwrap_err();
        assert!(matches!(err, ClientError::Protocol(_)), "{err}");
        handle.join().unwrap();

        let (path, handle) = scripted(|s| handshake(s, "{}", 0));
        let err = Client::connect(&path, TIMEOUT).unwrap_err();
        assert!(matches!(err, ClientError::NotPci), "{err}");
        handle.join().unwrap();

        // Capabilities are optional, and the device flags are kept.
        let (path, handle) = scripted(|s| handshake(s, "", PCI | VFIO_DEVICE_FLAGS_RESET));
        let client = Client::connect(&path, TIMEOUT).unwrap();
        assert!(client.resettable());
        assert_eq!(client.num_regions(), 9);
        assert_eq!(
            (client.max_msg_fds, client.max_data_xfer_size),
            (1, MAX_DATA_XFER_SIZE)
        );
        handle.join().unwrap();
    }

    #[test]
    fn test_requests_are_split_to_the_servers_limits() {
        let caps = r#"{"capabilities": {"max_msg_fds": 2, "max_data_xfer_size": 4096}}"#;
        let (path, handle) = scripted(move |s| {
            handshake(s, caps, PCI);
            // Five eventfds, two per message.
            for (start, count) in [(0, 2), (2, 2), (4, 1)] {
                let m = read_message(s);
                assert_eq!(m.command, Command::DeviceSetIrqs as u16);
                let mut f = Fields::new(&m.payload);
                let (_, _, index, m_start, m_count) = (
                    f.u32().unwrap(),
                    f.u32().unwrap(),
                    f.u32().unwrap(),
                    f.u32().unwrap(),
                    f.u32().unwrap(),
                );
                assert_eq!(
                    (index, m_start, m_count, m.fds),
                    (2, start, count, count as usize)
                );
                reply(s, &m, &[]);
            }
            // 10000 bytes, in 4096 byte pieces.
            for (offset, count) in [(0x100u64, 4096u32), (0x1100, 4096), (0x2100, 1808)] {
                let m = read_message(s);
                let mut f = Fields::new(&m.payload);
                assert_eq!((f.u64().unwrap(), f.u32().unwrap()), (offset, 3));
                assert_eq!(f.u32().unwrap(), count);
                reply_read(
                    s,
                    &m,
                    &vec![u8::try_from(offset >> 8).unwrap(); count as usize],
                );
            }
        });
        let mut client = Client::connect(&path, TIMEOUT).unwrap();
        let fds: Vec<EventFd> = (0..5).map(|_| EventFd::new(0).unwrap()).collect();
        let raw: Vec<RawFd> = fds.iter().map(|f| f.as_raw_fd()).collect();
        client.set_irqs_eventfds(2, 0, &raw).unwrap();
        let mut data = vec![0u8; 10000];
        client.region_read(3, 0x100, &mut data).unwrap();
        assert!(data[..4096].iter().all(|b| *b == 0x01));
        assert!(data[4096..8192].iter().all(|b| *b == 0x11));
        assert!(data[8192..].iter().all(|b| *b == 0x21));
        handle.join().unwrap();
    }

    #[test]
    fn test_region_info_with_capabilities_and_fd() {
        let (path, handle) = scripted(|s| {
            handshake(s, "{}", PCI);
            let info = |argsz: u32| {
                Payload::default()
                    .u32(argsz)
                    .u32(0x7)
                    .u32(2)
                    .u32(REGION_INFO_SIZE)
                    .u64(0x10000)
                    .u64(0x3000)
            };
            // First, too small: the server says how much room it needs.
            let m = read_message(s);
            let mut f = Fields::new(&m.payload);
            assert_eq!(f.u32().unwrap(), REGION_INFO_SIZE);
            reply(s, &m, &info(REGION_INFO_SIZE + 48).0);
            // Then the info with a type capability (skipped) and a sparse mmap capability, and
            // the file to map.
            let m = read_message(s);
            let mut f = Fields::new(&m.payload);
            assert_eq!(f.u32().unwrap(), REGION_INFO_SIZE + 48);
            let payload = info(REGION_INFO_SIZE + 48)
                .u16(2) // VFIO_REGION_INFO_CAP_TYPE
                .u16(1)
                .u32(REGION_INFO_SIZE + 16)
                .u64(0)
                .u16(u16::try_from(VFIO_REGION_INFO_CAP_SPARSE_MMAP).unwrap())
                .u16(1)
                .u32(0)
                .u32(1)
                .u32(0)
                .u64(0x2000)
                .u64(0x1000)
                .0;
            let file = EventFd::new(0).unwrap();
            let message = message(m.id, m.command, FLAGS_TYPE_REPLY, 0, &payload);
            s.send_with_fd(&message[..], file.as_raw_fd()).unwrap();
        });
        let mut client = Client::connect(&path, TIMEOUT).unwrap();
        let info = client.region_info(2).unwrap();
        assert_eq!((info.flags, info.size), (0x7, 0x10000));
        assert_eq!(info.sparse_areas, vec![(0x2000, 0x1000)]);
        let (_file, offset) = info.mmap.unwrap();
        assert_eq!(offset, 0x3000);
        handle.join().unwrap();
    }

    #[test]
    fn test_parse_sparse_areas_rejects_bad_lists() {
        let info = |caps: Payload| {
            let mut v = vec![0u8; REGION_INFO_SIZE as usize];
            v.extend_from_slice(&caps.0);
            v
        };
        let sparse = u16::try_from(VFIO_REGION_INFO_CAP_SPARSE_MMAP).unwrap();
        // Loops back on itself.
        let looped = info(Payload::default().u16(2).u16(1).u32(REGION_INFO_SIZE));
        parse_sparse_areas(&looped, REGION_INFO_SIZE).unwrap_err();
        // Claims more areas than there is room for.
        let liar = info(
            Payload::default()
                .u16(sparse)
                .u16(1)
                .u32(0)
                .u32(1000)
                .u32(0),
        );
        parse_sparse_areas(&liar, REGION_INFO_SIZE).unwrap_err();
        // Points into the region info itself, or past the end.
        parse_sparse_areas(&liar, 8).unwrap_err();
        parse_sparse_areas(&liar, 4096).unwrap_err();
    }

    #[test]
    fn test_region_io_fds() {
        let (path, handle) = scripted(|s| {
            handshake(s, "{}", PCI);
            let m = read_message(s);
            assert_eq!(m.command, Command::DeviceGetRegionIoFds as u16);
            let mut f = Fields::new(&m.payload);
            let argsz = f.u32().unwrap() as usize;
            assert!(argsz >= REGION_IO_FDS_SIZE + 3 * SUB_REGION_IOEVENTFD_SIZE);
            assert_eq!(
                (f.u32().unwrap(), f.u32().unwrap(), f.u32().unwrap()),
                (0, 0, 0)
            );
            let sub = |offset: u64, fd_index: u32, kind: u32, flags: u32, datamatch: u64| {
                Payload::default()
                    .u64(offset)
                    .u64(2)
                    .u32(fd_index)
                    .u32(kind)
                    .u32(flags)
                    .u32(0)
                    .u64(0)
                    .u64(datamatch)
                    .0
            };
            // Two doorbells sharing the first eventfd, one with a datamatch on the
            // second, and one of a type the client does not know.
            let mut payload = Payload::default()
                .u32(u32::try_from(REGION_IO_FDS_SIZE + 4 * SUB_REGION_IOEVENTFD_SIZE).unwrap())
                .u32(0)
                .u32(0)
                .u32(4)
                .0;
            payload.extend(sub(0x3000, 0, IO_FD_TYPE_IOEVENTFD, 0, 0));
            payload.extend(sub(0x3004, 0, IO_FD_TYPE_IOEVENTFD_SHADOW, 0, 0));
            payload.extend(sub(
                0x3008,
                1,
                IO_FD_TYPE_IOEVENTFD,
                IO_FD_FLAG_DATAMATCH,
                7,
            ));
            payload.extend(sub(0x300c, 1, 1, 0, 0));
            let (a, b) = (EventFd::new(0).unwrap(), EventFd::new(0).unwrap());
            let answer = message(m.id, m.command, FLAGS_TYPE_REPLY, 0, &payload);
            s.send_with_fds(&[answer.as_slice()], &[a.as_raw_fd(), b.as_raw_fd()])
                .unwrap();
            // Region 1: the server does not implement the request.
            let m = read_message(s);
            let e = message(m.id, m.command, FLAGS_TYPE_REPLY | FLAGS_ERROR, 95, &[]);
            s.write_all(&e).unwrap();
            // Region 2: an fd index past the fds sent.
            let m = read_message(s);
            let mut payload = Payload::default()
                .u32(u32::try_from(REGION_IO_FDS_SIZE + SUB_REGION_IOEVENTFD_SIZE).unwrap())
                .u32(0)
                .u32(2)
                .u32(1)
                .0;
            payload.extend(sub(0, 3, IO_FD_TYPE_IOEVENTFD, 0, 0));
            reply(s, &m, &payload);
        });
        let mut client = Client::connect(&path, TIMEOUT).unwrap();
        let io = client.region_io_fds(0).unwrap();
        let got: Vec<_> = io.iter().map(|e| (e.offset, e.size, e.datamatch)).collect();
        assert_eq!(
            got,
            vec![(0x3000, 2, None), (0x3004, 2, None), (0x3008, 2, Some(7))]
        );
        // The shared eventfd works through either copy.
        (&io[1].fd).write_all(&1u64.to_le_bytes()).unwrap();
        let mut count = [0u8; 8];
        (&io[0].fd).read_exact(&mut count).unwrap();
        assert_eq!(u64::from_le_bytes(count), 1);

        assert!(client.region_io_fds(1).unwrap().is_empty());
        let err = client.region_io_fds(2).unwrap_err();
        assert!(matches!(err, ClientError::Protocol(_)), "{err}");
        handle.join().unwrap();
    }
}
