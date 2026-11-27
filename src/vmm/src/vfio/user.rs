// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! A passthrough device emulated by another process and reached over a vfio-user socket.
//!
//! [vfio-user](https://github.com/nutanix/libvfio-user/blob/master/docs/vfio-user.rst) carries
//! the VFIO device API over a UNIX socket: the VMM (the client) reads and writes the device's
//! regions with messages, hands the device server file descriptors for guest memory so it can
//! DMA, and hands it eventfds to signal interrupts with. Regions the server can share are passed
//! as file descriptors as well, and are mapped into the guest like the BARs of a host device.

mod client;

use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

pub use client::{Client, ClientError};
use vfio_bindings::bindings::vfio::{
    VFIO_IRQ_SET_ACTION_TRIGGER, VFIO_IRQ_SET_DATA_EVENTFD, VFIO_PCI_CONFIG_REGION_INDEX,
    VFIO_PCI_MSIX_IRQ_INDEX, VFIO_PCI_NUM_REGIONS, VFIO_REGION_INFO_FLAG_MMAP,
};
use vm_memory::{GuestMemoryBackend, GuestMemoryRegion};
use vmm_sys_util::eventfd::EventFd;

use super::backend::{VfioBackend, VfioIoEvent, VfioRegionDesc};
use super::{VfioError, VfioRegionInfoCap, VfioRegionInfoCapSparseMmap, VfioRegionSparseMmapArea};
use crate::logger::{debug, error, warn};
use crate::utils::{u64_to_usize, usize_to_u64};
use crate::vstate::memory::GuestMemoryMmap;

/// How long a server has to answer a request before the device is treated as gone. Generous: a
/// vCPU waits this long at most, and only for a server that has stopped working.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// One region of the device as the server described it when the client connected.
#[derive(Debug, Default)]
struct VfioUserRegion {
    flags: u32,
    size: u64,
    /// File which maps the region, kept open for as long as the device exists.
    mmap: Option<(File, u64)>,
    sparse_areas: Vec<VfioRegionSparseMmapArea>,
}

/// An eventfd the server gave for writes to part of a BAR.
#[derive(Debug)]
struct VfioUserIoEvent {
    bar: u8,
    offset: u64,
    datamatch: Option<(u64, u64)>,
    fd: EventFd,
}

/// A device served over a vfio-user socket.
#[derive(Debug)]
pub struct VfioUserDevice {
    socket: PathBuf,
    /// Requests and their replies are not tagged, so one request at a time: vCPUs and the VMM
    /// thread can all access the device.
    client: Mutex<Client>,
    /// Region information, fetched once on connect. Indexed by region index.
    regions: Vec<VfioUserRegion>,
    msix_irq_count: u32,
    resettable: bool,
    io_events: Vec<VfioUserIoEvent>,
    /// Set once the connection is unusable, so a dead server costs one error and not one per
    /// guest access.
    disconnected: AtomicBool,
    /// Error replies to region accesses, counted so that a guest cannot flood the log with them.
    access_errors: AtomicU64,
}

impl VfioUserDevice {
    /// Connect to the vfio-user server listening on `socket` and fetch the device's regions and
    /// interrupts, and with `ioeventfds` the eventfds it wants for its doorbells. The server has
    /// [`DEFAULT_TIMEOUT`] to answer each request.
    ///
    /// Asking for ioeventfds is a request some servers cannot answer without losing track of
    /// the stream: those built on the `vfio_user` crate's `Server` reply with an error but leave
    /// the request's payload unread. Such servers need `ioeventfds` off.
    pub fn connect(socket: &Path, ioeventfds: bool) -> Result<Self, VfioError> {
        Self::connect_with_timeout(socket, DEFAULT_TIMEOUT, ioeventfds)
    }

    /// [`Self::connect`] with a timeout of `timeout` for each request.
    pub fn connect_with_timeout(
        socket: &Path,
        timeout: Duration,
        ioeventfds: bool,
    ) -> Result<Self, VfioError> {
        debug!("vfio-user: connecting to {}", socket.display());
        let connect_err = |err| VfioError::VfioUserConnect(socket.to_path_buf(), err);
        let mut client = Client::connect(socket, timeout).map_err(connect_err)?;

        let num_regions = client.num_regions().min(VFIO_PCI_NUM_REGIONS);
        let mut regions = Vec::new();
        for index in 0..VFIO_PCI_NUM_REGIONS {
            if index >= num_regions {
                regions.push(VfioUserRegion::default());
                continue;
            }
            let info = client.region_info(index).map_err(connect_err)?;
            let mut flags = info.flags;
            // A region can only be mapped if the server handed over a file to map.
            if info.mmap.is_none() {
                flags &= !VFIO_REGION_INFO_FLAG_MMAP;
            }
            let region = VfioUserRegion {
                flags,
                size: info.size,
                mmap: info.mmap,
                sparse_areas: info
                    .sparse_areas
                    .iter()
                    .map(|&(offset, size)| VfioRegionSparseMmapArea { offset, size })
                    .collect(),
            };
            debug!("vfio-user: region {index}: {region:?}");
            regions.push(region);
        }

        // Doorbells the server wants as eventfds, for the BARs.
        let mut io_events = Vec::new();
        for bar in 0..VFIO_PCI_NUM_REGIONS.min(6) {
            if !ioeventfds || regions[bar as usize].size == 0 {
                continue;
            }
            for io_fd in client.region_io_fds(bar).map_err(connect_err)? {
                let datamatch = match (io_fd.datamatch, io_fd.size) {
                    (None, _) => None,
                    (Some(value), size @ (1 | 2 | 4 | 8)) => Some((value, size)),
                    (Some(_), size) => {
                        warn!("vfio-user: ignoring a datamatch ioeventfd {size} bytes wide");
                        continue;
                    }
                };
                debug!(
                    "vfio-user: ioeventfd for BAR{bar} at {:#x} (datamatch {datamatch:?})",
                    io_fd.offset
                );
                io_events.push(VfioUserIoEvent {
                    bar: u8::try_from(bar).unwrap(),
                    offset: io_fd.offset,
                    datamatch,
                    // SAFETY: the file is an eventfd the server sent, owned only here.
                    fd: unsafe { EventFd::from_raw_fd(io_fd.fd.into_raw_fd()) },
                });
            }
        }

        let msix_irq_count = client
            .irq_count(VFIO_PCI_MSIX_IRQ_INDEX)
            .map_err(connect_err)?;
        let resettable = client.resettable();
        debug!("vfio-user: {msix_irq_count} MSI-X irqs, resettable: {resettable}");

        Ok(Self {
            socket: socket.to_path_buf(),
            client: Mutex::new(client),
            regions,
            msix_irq_count,
            resettable,
            io_events,
            disconnected: AtomicBool::new(false),
            access_errors: AtomicU64::new(0),
        })
    }

    /// Socket the device is served on.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Let the server DMA to and from all of guest memory, at the guest's physical addresses.
    ///
    /// The server maps the memory from the file descriptors it is sent, so every region has to
    /// be a shared mapping of a file. Firecracker only backs guest memory that way when a device
    /// which needs it is configured before boot.
    pub fn dma_map_guest_memory(&self, guest_memory: &GuestMemoryMmap) -> Result<(), VfioError> {
        let mut client = self.client.lock().expect("Poisoned lock");
        for region in guest_memory.iter() {
            let gpa = region.start_addr().0;
            let size = region.len();
            let file_offset = region
                .file_offset()
                .filter(|_| region.is_shared())
                .ok_or(VfioError::GuestMemoryNotShareable)?;
            debug!(
                "vfio-user: DMA map guest memory: [{gpa:#x}..{:#x}] at offset {:#x}",
                gpa + size,
                file_offset.start()
            );
            client
                .dma_map(
                    file_offset.start(),
                    gpa,
                    size,
                    file_offset.file().as_raw_fd(),
                )
                .map_err(VfioError::VfioUser)?;
        }
        Ok(())
    }

    fn region(&self, index: u32) -> Option<&VfioUserRegion> {
        self.regions.get(u64_to_usize(u64::from(index)))
    }

    /// Clamp an access of `len` bytes at `offset` to the region. Returns how many bytes of it
    /// the region holds.
    fn accessible_len(&self, index: u32, offset: u64, len: usize) -> usize {
        let size = self.region(index).map_or(0, |r| r.size);
        let available = size.saturating_sub(offset);
        u64_to_usize(available.min(usize_to_u64(len)))
    }

    fn connected(&self) -> bool {
        !self.disconnected.load(Ordering::Relaxed)
    }

    /// Deal with a failed request. A fatal error makes the device gone for good; an error reply
    /// fails only this access.
    fn failed(&self, what: std::fmt::Arguments, err: &ClientError) {
        if err.is_fatal() {
            if !self.disconnected.swap(true, Ordering::Relaxed) {
                error!(
                    "vfio-user: {what} failed, treating the device at {} as gone: {err}",
                    self.socket.display()
                );
            }
            return;
        }
        // The first few, then every power of two.
        let count = self.access_errors.fetch_add(1, Ordering::Relaxed) + 1;
        if count <= 8 || count.is_power_of_two() {
            warn!(
                "vfio-user: {what} failed ({count} failed accesses so far) on {}: {err}",
                self.socket.display()
            );
        }
    }
}

impl VfioBackend for VfioUserDevice {
    fn region_read(&self, index: u32, data: &mut [u8], offset: u64) {
        let total_len = data.len();
        let len = self.accessible_len(index, offset, total_len);
        let (inside, outside) = data.split_at_mut(len);
        // Config space past what the server implements reads as zeroes: a 256 byte config space
        // read as 4K has no extended capabilities. Anywhere else, reads past the end of a region
        // read as all ones, like reads nothing decodes.
        if index == VFIO_PCI_CONFIG_REGION_INDEX {
            outside.fill(0);
        } else {
            if !outside.is_empty() {
                warn!(
                    "vfio-user: read of {total_len:#x} bytes at {offset:#x} runs past the end of \
                     region {index}"
                );
            }
            outside.fill(0xff);
        }
        if inside.is_empty() {
            return;
        }
        if !self.connected() {
            inside.fill(0xff);
            return;
        }
        let result = self
            .client
            .lock()
            .expect("Poisoned lock")
            .region_read(index, offset, inside);
        if let Err(err) = result {
            self.failed(
                format_args!("read of {len:#x} bytes at {offset:#x} of region {index}"),
                &err,
            );
            inside.fill(0xff);
        }
    }

    fn region_write(&self, index: u32, data: &[u8], offset: u64) {
        let len = self.accessible_len(index, offset, data.len());
        if len != data.len() && index != VFIO_PCI_CONFIG_REGION_INDEX {
            warn!(
                "vfio-user: write of {:#x} bytes at {offset:#x} runs past the end of region \
                 {index}",
                data.len()
            );
        }
        if len == 0 || !self.connected() {
            return;
        }
        let result =
            self.client
                .lock()
                .expect("Poisoned lock")
                .region_write(index, offset, &data[..len]);
        if let Err(err) = result {
            self.failed(
                format_args!("write of {len:#x} bytes at {offset:#x} of region {index}"),
                &err,
            );
        }
    }

    fn region_size(&self, index: u32) -> u64 {
        self.region(index).map_or(0, |r| r.size)
    }

    fn region_desc(&self, index: u32) -> VfioRegionDesc {
        let Some(region) = self.region(index) else {
            return VfioRegionDesc::default();
        };
        let mut caps = Vec::new();
        if !region.sparse_areas.is_empty() {
            caps.push(VfioRegionInfoCap::SparseMmap(VfioRegionInfoCapSparseMmap {
                areas: region.sparse_areas.clone(),
            }));
        }
        // The VMM emulates the MSI-X table whatever the server does, so a region holding it can
        // be mapped everywhere except the table itself.
        caps.push(VfioRegionInfoCap::MsixMappable);
        VfioRegionDesc {
            flags: region.flags,
            size: region.size,
            mmap: region
                .mmap
                .as_ref()
                .map(|(file, offset)| (file.as_raw_fd(), *offset)),
            caps,
        }
    }

    fn msix_irq_count(&self) -> u32 {
        self.msix_irq_count
    }

    fn enable_msix(&self, fds: &[&EventFd]) -> Result<(), VfioError> {
        let raw_fds: Vec<RawFd> = fds.iter().map(|fd| fd.as_raw_fd()).collect();
        self.client
            .lock()
            .expect("Poisoned lock")
            .set_irqs_eventfds(
                VFIO_PCI_MSIX_IRQ_INDEX,
                VFIO_IRQ_SET_DATA_EVENTFD | VFIO_IRQ_SET_ACTION_TRIGGER,
                &raw_fds,
            )
            .map_err(VfioError::VfioUser)
    }

    fn reset(&self) {
        if !self.resettable || !self.connected() {
            return;
        }
        let result = self.client.lock().expect("Poisoned lock").reset();
        if let Err(err) = result {
            self.failed(format_args!("device reset"), &err);
        }
    }

    fn is_kernel(&self) -> bool {
        false
    }

    fn io_events(&self) -> Vec<VfioIoEvent<'_>> {
        self.io_events
            .iter()
            .map(|e| VfioIoEvent {
                bar: e.bar,
                offset: e.offset,
                datamatch: e.datamatch,
                fd: &e.fd,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Write;
    use std::sync::{Arc, Mutex as StdMutex};

    use vfio_bindings_user::bindings::vfio::vfio_region_info;
    use vfio_user::{DmaMapFlags, DmaUnmapFlags, IrqInfo, Server, ServerBackend, ServerRegion};
    use vm_memory::{GuestAddress, GuestRegionCollection};

    use super::*;
    use crate::test_utils::single_region_mem;
    use crate::vmm_config::machine_config::HugePageConfig;
    use crate::vstate::memory::{GuestRegionMmapExt, MemfdBacking};

    const BAR0_SIZE: u64 = 0x1000;
    const MSIX_COUNT: u32 = 3;
    /// A read of BAR0 at this offset kills the server.
    const CRASH_OFFSET: u64 = 0x800;
    /// Accesses to BAR0 at this offset fail with an error reply.
    const ERROR_OFFSET: u64 = 0x900;
    /// A read of BAR0 at this offset takes the server longer than the test client's timeout.
    const HANG_OFFSET: u64 = 0xa00;
    /// The test client's timeout.
    const TIMEOUT: Duration = Duration::from_millis(200);

    #[derive(Debug, Default)]
    struct Seen {
        dma_maps: Vec<(u64, u64, u64)>,
        /// (start, count) of each SET_IRQS request.
        set_irqs: Vec<(u32, usize)>,
        bar0_writes: Vec<(u64, Vec<u8>)>,
        resets: usize,
    }

    struct FakeDevice {
        config: [u8; 256],
        seen: Arc<StdMutex<Seen>>,
    }

    impl ServerBackend for FakeDevice {
        fn region_read(
            &mut self,
            region: u32,
            offset: u64,
            data: &mut [u8],
        ) -> std::io::Result<()> {
            match region {
                VFIO_PCI_CONFIG_REGION_INDEX => {
                    let start = u64_to_usize(offset);
                    data.copy_from_slice(&self.config[start..start + data.len()]);
                }
                0 => {
                    assert_ne!(offset, CRASH_OFFSET, "the server crashes");
                    if offset == ERROR_OFFSET {
                        return Err(std::io::Error::from_raw_os_error(libc::EIO));
                    }
                    if offset == HANG_OFFSET {
                        std::thread::sleep(TIMEOUT * 3);
                    }
                    data.fill(0xab);
                }
                _ => panic!("unexpected read of region {region}"),
            }
            Ok(())
        }

        fn region_write(&mut self, region: u32, offset: u64, data: &[u8]) -> std::io::Result<()> {
            assert_eq!(region, 0);
            if offset == ERROR_OFFSET {
                return Err(std::io::Error::from_raw_os_error(libc::EBUSY));
            }
            self.seen
                .lock()
                .unwrap()
                .bar0_writes
                .push((offset, data.to_vec()));
            Ok(())
        }

        fn dma_map(
            &mut self,
            _flags: DmaMapFlags,
            offset: u64,
            address: u64,
            size: u64,
            fd: Option<File>,
        ) -> std::io::Result<()> {
            assert!(fd.is_some());
            self.seen
                .lock()
                .unwrap()
                .dma_maps
                .push((address, size, offset));
            Ok(())
        }

        fn dma_unmap(&mut self, _: DmaUnmapFlags, _: u64, _: u64) -> std::io::Result<()> {
            Ok(())
        }

        fn reset(&mut self) -> std::io::Result<()> {
            self.seen.lock().unwrap().resets += 1;
            Ok(())
        }

        fn set_irqs(
            &mut self,
            index: u32,
            _flags: u32,
            start: u32,
            count: u32,
            mut fds: Vec<File>,
        ) -> std::io::Result<()> {
            assert_eq!(index, VFIO_PCI_MSIX_IRQ_INDEX);
            assert_eq!(usize::try_from(count).unwrap(), fds.len());
            self.seen.lock().unwrap().set_irqs.push((start, fds.len()));
            // Signal the second vector right away.
            if let Some(fd) = 1u32
                .checked_sub(start)
                .and_then(|i| fds.get_mut(i as usize))
            {
                fd.write_all(&1u64.to_le_bytes())?;
            }
            Ok(())
        }
    }

    fn serve(socket: &Path) -> (Arc<StdMutex<Seen>>, std::thread::JoinHandle<()>) {
        let regions = (0..VFIO_PCI_NUM_REGIONS)
            .map(|index| {
                let size = match index {
                    0 => BAR0_SIZE,
                    VFIO_PCI_CONFIG_REGION_INDEX => 256,
                    _ => 0,
                };
                ServerRegion {
                    region_info: vfio_region_info {
                        argsz: u32::try_from(std::mem::size_of::<vfio_region_info>()).unwrap(),
                        index,
                        size,
                        // The server claims the region is mappable, but sends no file.
                        flags: if size != 0 { 0x7 } else { 0 },
                        ..Default::default()
                    },
                    sparse_areas: Vec::new(),
                    mmap_fd: None,
                }
            })
            .collect();
        let irqs = (0..5)
            .map(|index| IrqInfo {
                index,
                flags: 0,
                count: if index == VFIO_PCI_MSIX_IRQ_INDEX {
                    MSIX_COUNT
                } else {
                    0
                },
            })
            .collect();
        let server = Server::new(socket, true, irqs, regions).unwrap();
        let seen = Arc::new(StdMutex::new(Seen::default()));
        let mut device = FakeDevice {
            config: std::array::from_fn(|i| u8::try_from(i).unwrap()),
            seen: seen.clone(),
        };
        let handle = std::thread::spawn(move || {
            let _ = server.run(&mut device);
        });
        (seen, handle)
    }

    fn socket_path(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("fc-vfio-user-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    fn memfd_mem(size: usize) -> GuestMemoryMmap {
        let mut backing = MemfdBacking::new(usize_to_u64(size), HugePageConfig::None).unwrap();
        let regions = backing
            .allocate(&[(GuestAddress(0), size)], false, HugePageConfig::None)
            .unwrap();
        GuestRegionCollection::from_regions(
            regions
                .into_iter()
                .map(|r| GuestRegionMmapExt::dram_from_mmap_region(r, 0))
                .collect(),
        )
        .unwrap()
    }

    #[test]
    fn test_vfio_user_device() {
        let socket = socket_path("device");
        let (seen, handle) = serve(&socket);

        VfioUserDevice::connect(Path::new("/nonexistent/vfio-user.sock"), false).unwrap_err();
        // The test server is the crate's: no ioeventfds.
        let device = VfioUserDevice::connect(&socket, false).unwrap();
        assert_eq!(device.socket(), socket.as_path());
        assert!(!device.is_kernel());
        assert_eq!(device.msix_irq_count(), MSIX_COUNT);

        // Regions without a file to map are not mappable, whatever their flags say.
        let desc = device.region_desc(0);
        assert_eq!(desc.size, BAR0_SIZE);
        assert_eq!(desc.flags & VFIO_REGION_INFO_FLAG_MMAP, 0);
        assert!(desc.mmap.is_none());
        assert!(
            desc.caps
                .iter()
                .any(|c| matches!(c, VfioRegionInfoCap::MsixMappable))
        );
        assert_eq!(device.region_size(5), 0);
        assert_eq!(device.region_size(VFIO_PCI_NUM_REGIONS + 3), 0);

        // A 4K config space read of a 256 byte config space: no extended capabilities.
        let mut config = [0x55u8; 4096];
        device.region_read(VFIO_PCI_CONFIG_REGION_INDEX, &mut config, 0);
        assert!(
            config[..256]
                .iter()
                .enumerate()
                .all(|(i, b)| usize::from(*b) == i)
        );
        assert!(config[256..].iter().all(|b| *b == 0));

        // Reads past the end of a BAR read as all ones; writes past it are cut off.
        let mut data = [0u8; 8];
        device.region_read(0, &mut data, BAR0_SIZE - 4);
        assert_eq!(data, [0xab, 0xab, 0xab, 0xab, 0xff, 0xff, 0xff, 0xff]);
        device.region_write(0, &[1, 2, 3, 4, 5, 6], BAR0_SIZE - 2);
        device.region_write(0, &[9], BAR0_SIZE);

        let fds: Vec<EventFd> = (0..MSIX_COUNT)
            .map(|_| EventFd::new(libc::EFD_NONBLOCK).unwrap())
            .collect();
        device.enable_msix(&fds.iter().collect::<Vec<_>>()).unwrap();
        assert_eq!(fds[1].read().unwrap(), 1);
        fds[0].read().unwrap_err();

        // Anonymous memory cannot be shared with the server.
        assert!(matches!(
            device.dma_map_guest_memory(&single_region_mem(0x10000)),
            Err(VfioError::GuestMemoryNotShareable)
        ));
        device.dma_map_guest_memory(&memfd_mem(0x10000)).unwrap();

        device.reset();
        // The server handles requests in order, so once this read returns, everything sent
        // before it has been seen.
        device.region_read(0, &mut data[..4], 0);
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.dma_maps, vec![(0, 0x10000, 0)]);
            // The server takes one fd per message, so one request per vector.
            assert_eq!(seen.set_irqs, vec![(0, 1), (1, 1), (2, 1)]);
            assert_eq!(seen.bar0_writes, vec![(BAR0_SIZE - 2, vec![1, 2])]);
            assert_eq!(seen.resets, 1);
        }

        drop(device);
        handle.join().unwrap();
    }

    #[test]
    fn test_vfio_user_device_server_gone() {
        let socket = socket_path("gone");
        let (_seen, handle) = serve(&socket);
        let device = VfioUserDevice::connect(&socket, false).unwrap();

        let mut data = [0u8; 4];
        device.region_read(0, &mut data, 0);
        assert_eq!(data, [0xab; 4]);

        // The server dies while handling this read.
        device.region_read(0, &mut data, CRASH_OFFSET);
        assert_eq!(data, [0xff; 4]);
        assert!(handle.join().is_err());
        assert!(!device.connected());

        // From now on, nothing is sent and everything reads as all ones.
        data.fill(0);
        device.region_read(0, &mut data, 0);
        assert_eq!(data, [0xff; 4]);
        device.region_write(0, &data, 0);
        device.reset();
    }

    #[test]
    fn test_vfio_user_device_error_reply() {
        let socket = socket_path("error");
        let (seen, handle) = serve(&socket);
        let device = VfioUserDevice::connect(&socket, false).unwrap();

        // The server answers with a bare error header. The access fails on its own: it reads as
        // all ones, and the connection carries on.
        let mut data = [0u8; 4];
        device.region_read(0, &mut data, ERROR_OFFSET);
        assert_eq!(data, [0xff; 4]);
        device.region_write(0, &[1, 2], ERROR_OFFSET);
        assert!(device.connected());
        assert_eq!(device.access_errors.load(Ordering::Relaxed), 2);

        device.region_read(0, &mut data, 0);
        assert_eq!(data, [0xab; 4]);
        device.region_write(0, &[3, 4], 0x10);
        device.region_read(0, &mut data, 0);
        assert_eq!(seen.lock().unwrap().bar0_writes, vec![(0x10, vec![3, 4])]);

        drop(device);
        handle.join().unwrap();
    }

    #[test]
    fn test_vfio_user_device_server_hangs() {
        let socket = socket_path("hang");
        let (_seen, handle) = serve(&socket);
        let device = VfioUserDevice::connect_with_timeout(&socket, TIMEOUT, false).unwrap();

        // The server takes longer than the timeout: the access gives up, and the device is gone.
        let mut data = [0u8; 4];
        let start = std::time::Instant::now();
        device.region_read(0, &mut data, HANG_OFFSET);
        let waited = start.elapsed();
        assert_eq!(data, [0xff; 4]);
        assert!(!device.connected());
        assert!(
            TIMEOUT <= waited && waited < TIMEOUT * 3,
            "waited {waited:?}"
        );

        // A late reply is never read: nothing more is sent.
        data.fill(0);
        device.region_read(0, &mut data, 0);
        assert_eq!(data, [0xff; 4]);

        drop(device);
        handle.join().unwrap();
    }
}
