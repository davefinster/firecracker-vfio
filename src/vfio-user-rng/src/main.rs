// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! A virtio-rng PCI device served over vfio-user.
//!
//! ```text
//! vfio-user-rng --socket /run/rng.sock [--verbose]
//! ```
//!
//! Then attach it to a microVM with `PUT /device-passthrough/rng0`
//! `{"id": "rng0", "socket": "/run/rng.sock"}`. The guest's `virtio_rng` driver binds to it and
//! `/dev/hwrng` reads random bytes this process writes into guest memory.
//!
//! One client at a time. When it disconnects the device is reset and the next one is accepted.

mod device;
mod memory;

use std::mem::size_of;
use std::path::PathBuf;
use std::process::ExitCode;

use vfio_bindings::bindings::vfio::{
    VFIO_IRQ_INFO_EVENTFD, VFIO_PCI_BAR0_REGION_INDEX, VFIO_PCI_CONFIG_REGION_INDEX,
    VFIO_PCI_MSIX_IRQ_INDEX, VFIO_PCI_NUM_IRQS, VFIO_PCI_NUM_REGIONS, VFIO_REGION_INFO_FLAG_READ,
    VFIO_REGION_INFO_FLAG_WRITE, vfio_region_info,
};
use vfio_user::{IrqInfo, Server, ServerRegion};

use crate::device::{BAR0_SIZE, CONFIG_SIZE, MSIX_VECTORS, RngDevice};

fn regions() -> Vec<ServerRegion> {
    (0..VFIO_PCI_NUM_REGIONS)
        .map(|index| {
            let size = match index {
                VFIO_PCI_CONFIG_REGION_INDEX => CONFIG_SIZE as u64,
                VFIO_PCI_BAR0_REGION_INDEX => BAR0_SIZE,
                _ => 0,
            };
            let flags = if size == 0 {
                0
            } else {
                VFIO_REGION_INFO_FLAG_READ | VFIO_REGION_INFO_FLAG_WRITE
            };
            ServerRegion {
                region_info: vfio_region_info {
                    argsz: u32::try_from(size_of::<vfio_region_info>()).unwrap(),
                    index,
                    size,
                    flags,
                    ..Default::default()
                },
                sparse_areas: Vec::new(),
                // Nothing is shared: every BAR access traps and is sent here.
                mmap_fd: None,
            }
        })
        .collect()
}

fn irqs() -> Vec<IrqInfo> {
    (0..VFIO_PCI_NUM_IRQS)
        .map(|index| {
            if index == VFIO_PCI_MSIX_IRQ_INDEX {
                IrqInfo {
                    index,
                    flags: VFIO_IRQ_INFO_EVENTFD,
                    count: u32::from(MSIX_VECTORS),
                }
            } else {
                IrqInfo {
                    index,
                    flags: 0,
                    count: 0,
                }
            }
        })
        .collect()
}

fn usage() -> ExitCode {
    eprintln!("usage: vfio-user-rng --socket PATH [--verbose]");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let mut socket = None;
    let mut verbose = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => socket = args.next().map(PathBuf::from),
            "--verbose" | "-v" => verbose = true,
            _ => return usage(),
        }
    }
    let Some(socket) = socket else {
        return usage();
    };

    let server = match Server::new(&socket, true, irqs(), regions()) {
        Ok(server) => server,
        Err(err) => {
            eprintln!(
                "vfio-user-rng: cannot listen on {}: {err}",
                socket.display()
            );
            return ExitCode::FAILURE;
        }
    };
    eprintln!("vfio-user-rng: listening on {}", socket.display());

    let mut device = RngDevice::new(verbose);
    loop {
        let result = server.run(&mut device);
        let stats = device.stats;
        eprintln!(
            "vfio-user-rng: client gone ({}): {} notifications, {} buffers, {} bytes, {} \
             interrupts",
            match result {
                Ok(()) => "disconnected".to_string(),
                Err(err) => err.to_string(),
            },
            stats.notifications,
            stats.buffers,
            stats.bytes,
            stats.interrupts
        );
        device.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};

    use vfio_bindings::bindings::vfio::{VFIO_IRQ_SET_ACTION_TRIGGER, VFIO_IRQ_SET_DATA_EVENTFD};

    use super::*;

    const GPA: u64 = 0x10_0000;
    const MEM_SIZE: usize = 0x10_0000;
    const DESC: u64 = GPA;
    const AVAIL: u64 = GPA + 0x1000;
    const USED: u64 = GPA + 0x2000;
    const BUFFERS: u64 = GPA + 0x8000;
    const QSIZE: u16 = 16;

    fn memfd(size: usize) -> File {
        // SAFETY: plain memfd_create with a valid name.
        let fd = unsafe { libc::memfd_create(c"guest".as_ptr(), 0) };
        assert!(fd >= 0);
        // SAFETY: fd is a freshly created, owned file descriptor.
        let mut file = unsafe { File::from_raw_fd(fd) };
        file.write_all(&vec![0u8; size]).unwrap();
        file
    }

    fn eventfd() -> File {
        // SAFETY: plain eventfd creation.
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK) };
        assert!(fd >= 0);
        // SAFETY: fd is a freshly created, owned file descriptor.
        unsafe { File::from_raw_fd(fd) }
    }

    fn bar_write(client: &mut vfio_user::Client, offset: u64, data: &[u8]) {
        client
            .region_write(VFIO_PCI_BAR0_REGION_INDEX, offset, data)
            .unwrap();
    }

    /// Drive the device the way the Linux virtio-pci and virtio-rng drivers do, over a real
    /// vfio-user connection.
    #[test]
    fn test_end_to_end() {
        let dir = std::env::temp_dir().join(format!("vfio-user-rng-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("rng.sock");
        let _ = std::fs::remove_file(&socket);
        let server = Server::new(&socket, true, irqs(), regions()).unwrap();
        let handle = std::thread::spawn(move || {
            let mut device = RngDevice::new(false);
            server.run(&mut device).unwrap();
            device.stats
        });

        let mut client = vfio_user::Client::new(&socket).unwrap();
        assert!(client.resettable());
        assert_eq!(
            client.region(VFIO_PCI_BAR0_REGION_INDEX).unwrap().size,
            BAR0_SIZE
        );
        assert_eq!(
            client.get_irq_info(VFIO_PCI_MSIX_IRQ_INDEX).unwrap().count,
            u32::from(MSIX_VECTORS)
        );

        let mut id = [0u8; 4];
        client
            .region_read(VFIO_PCI_CONFIG_REGION_INDEX, 0, &mut id)
            .unwrap();
        assert_eq!(id, [0xf4, 0x1a, 0x44, 0x10]);

        // Guest memory, shared with the device. The test keeps its own mapping to play driver.
        let mem_file = memfd(MEM_SIZE);
        client
            .dma_map(0, GPA, MEM_SIZE as u64, mem_file.as_raw_fd())
            .unwrap();
        let mut guest = memory::GuestMemory::default();
        guest.map(GPA, MEM_SIZE as u64, &mem_file, 0).unwrap();

        let irq = eventfd();
        let config_irq = eventfd();
        client
            .set_irqs(
                VFIO_PCI_MSIX_IRQ_INDEX,
                VFIO_IRQ_SET_DATA_EVENTFD | VFIO_IRQ_SET_ACTION_TRIGGER,
                0,
                2,
                &[config_irq.as_raw_fd(), irq.as_raw_fd()],
            )
            .unwrap();

        // Feature negotiation and queue setup.
        bar_write(&mut client, 0x14, &[1 | 2]); // ACKNOWLEDGE | DRIVER
        bar_write(&mut client, 0x08, &1u32.to_le_bytes());
        bar_write(&mut client, 0x0c, &1u32.to_le_bytes()); // VERSION_1
        bar_write(&mut client, 0x14, &[1 | 2 | 8]); // FEATURES_OK
        bar_write(&mut client, 0x16, &0u16.to_le_bytes());
        bar_write(&mut client, 0x18, &QSIZE.to_le_bytes());
        bar_write(&mut client, 0x1a, &1u16.to_le_bytes());
        for (offset, addr) in [(0x20, DESC), (0x28, AVAIL), (0x30, USED)] {
            let (lo, hi) = (addr & 0xffff_ffff, addr >> 32);
            bar_write(
                &mut client,
                offset,
                &u32::try_from(lo).unwrap().to_le_bytes(),
            );
            bar_write(
                &mut client,
                offset + 4,
                &u32::try_from(hi).unwrap().to_le_bytes(),
            );
        }
        bar_write(&mut client, 0x1c, &1u16.to_le_bytes());
        bar_write(&mut client, 0x14, &[1 | 2 | 8 | 4]); // DRIVER_OK

        // Three device-writable buffers; the second is a chain of two descriptors.
        let descs: [(u64, u32, u16, u16); 4] = [
            (BUFFERS, 64, 2, 0),
            (BUFFERS + 0x100, 32, 2 | 1, 2),
            (BUFFERS + 0x200, 32, 2, 0),
            (BUFFERS + 0x300, 128, 2, 0),
        ];
        for (i, (addr, len, flags, next)) in descs.iter().enumerate() {
            let d = DESC + 16 * i as u64;
            guest.write(d, &addr.to_le_bytes()).unwrap();
            guest.write_u32(d + 8, *len).unwrap();
            guest.write_u16(d + 12, *flags).unwrap();
            guest.write_u16(d + 14, *next).unwrap();
        }
        for (slot, head) in [0u16, 1, 3].iter().enumerate() {
            guest.write_u16(AVAIL + 4 + 2 * slot as u64, *head).unwrap();
        }
        guest.write_u16(AVAIL + 2, 3).unwrap();

        bar_write(&mut client, 0x2000, &0u16.to_le_bytes()); // notify queue 0

        assert_eq!(guest.read_u16(USED + 2), Some(3));
        let used: Vec<(u32, u32)> = (0..3)
            .map(|i| {
                let e = USED + 4 + 8 * i;
                (guest.read_u32(e).unwrap(), guest.read_u32(e + 4).unwrap())
            })
            .collect();
        assert_eq!(used, vec![(0, 64), (1, 64), (3, 128)]);

        let mut buf = [0u8; 128];
        guest.read(BUFFERS + 0x300, &mut buf).unwrap();
        assert!(buf.iter().any(|b| *b != 0), "buffer was not filled");

        let mut count = [0u8; 8];
        (&irq).read_exact(&mut count).unwrap();
        assert_eq!(u64::from_le_bytes(count), 1);
        assert!((&config_irq).read_exact(&mut count).is_err());

        drop(client);
        let stats = handle.join().unwrap();
        assert_eq!(stats.buffers, 3);
        assert_eq!(stats.bytes, 256);
        assert_eq!(stats.interrupts, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
