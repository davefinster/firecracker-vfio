// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! A modern (virtio 1.x) virtio-rng PCI device.
//!
//! Everything lives in BAR0, which is never mapped into the guest, so every access the driver
//! makes reaches this process:
//!
//! | BAR0 offset | What |
//! | --- | --- |
//! | `0x0000` | virtio common configuration |
//! | `0x1000` | ISR status |
//! | `0x2000` | queue notifications (one address for all queues) |
//! | `0x3000` | MSI-X table (emulated by the VMM, never seen here) |
//! | `0x3800` | MSI-X pending bit array |
//!
//! The device has one queue. A notification makes it fill every buffer the driver has made
//! available with random bytes, then signal the queue's MSI-X vector.

use std::fs::File;
use std::io::Write;
use std::sync::atomic::{Ordering, fence};

use vfio_bindings::bindings::vfio::{
    VFIO_IRQ_SET_ACTION_TRIGGER, VFIO_IRQ_SET_DATA_EVENTFD, VFIO_IRQ_SET_DATA_NONE,
    VFIO_PCI_BAR0_REGION_INDEX, VFIO_PCI_CONFIG_REGION_INDEX, VFIO_PCI_MSIX_IRQ_INDEX,
};
use vfio_user::{DmaMapFlags, DmaUnmapFlags, ServerBackend};

use crate::memory::GuestMemory;

/// Size of the PCI config space the device implements (no extended config space).
pub const CONFIG_SIZE: usize = 256;
/// Size of BAR0.
pub const BAR0_SIZE: u64 = 0x4000;
/// MSI-X vectors: one for config changes, one for the queue.
pub const MSIX_VECTORS: u16 = 2;

const COMMON_CFG_OFFSET: u64 = 0x0000;
/// `struct virtio_pci_common_cfg` of virtio 1.0.
const COMMON_CFG_LEN: u64 = COMMON_CFG_SIZE as u64;
const COMMON_CFG_SIZE: usize = 0x38;
const ISR_OFFSET: u64 = 0x1000;
const ISR_LEN: u64 = 4;
const NOTIFY_OFFSET: u64 = 0x2000;
const NOTIFY_LEN: u64 = 4;
const MSIX_TABLE_OFFSET: u32 = 0x3000;
const MSIX_PBA_OFFSET: u32 = 0x3800;

const VIRTIO_PCI_VENDOR_ID: u16 = 0x1af4;
/// 0x1040 + virtio device type 4 (entropy source).
const VIRTIO_PCI_DEVICE_ID_RNG: u16 = 0x1044;

const PCI_CAP_ID_VNDR: u8 = 0x09;
const PCI_CAP_ID_MSIX: u8 = 0x11;
const VIRTIO_PCI_CAP_COMMON_CFG: u8 = 1;
const VIRTIO_PCI_CAP_NOTIFY_CFG: u8 = 2;
const VIRTIO_PCI_CAP_ISR_CFG: u8 = 3;

const VIRTIO_F_VERSION_1: u64 = 1 << 32;
const DEVICE_FEATURES: u64 = VIRTIO_F_VERSION_1;

const VIRTIO_STATUS_DRIVER_OK: u8 = 4;
const VIRTIO_MSI_NO_VECTOR: u16 = 0xffff;

const VIRTQ_DESC_F_NEXT: u16 = 1;
const VIRTQ_DESC_F_WRITE: u16 = 2;
const VIRTQ_AVAIL_F_NO_INTERRUPT: u16 = 1;
const QUEUE_SIZE_MAX: u16 = 256;
/// Cap on the bytes handed out per buffer, so a huge buffer cannot stall the device.
const MAX_BYTES_PER_BUFFER: u32 = 64 * 1024;

/// Split virtqueue state.
#[derive(Debug, Default, Clone)]
struct Queue {
    size: u16,
    msix_vector: u16,
    enable: bool,
    desc: u64,
    avail: u64,
    used: u64,
    next_avail: u16,
    next_used: u16,
}

impl Queue {
    fn new() -> Self {
        Queue {
            size: QUEUE_SIZE_MAX,
            msix_vector: VIRTIO_MSI_NO_VECTOR,
            ..Default::default()
        }
    }
}

/// Counters, printed when a client disconnects.
#[derive(Debug, Default, Clone, Copy)]
pub struct Stats {
    pub notifications: u64,
    pub buffers: u64,
    pub bytes: u64,
    pub interrupts: u64,
}

/// The virtio-rng device.
#[derive(Debug)]
pub struct RngDevice {
    config: [u8; CONFIG_SIZE],
    /// Bits of each config space byte the driver may change.
    config_wmask: [u8; CONFIG_SIZE],
    memory: GuestMemory,
    irqs: Vec<Option<File>>,
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    msix_config: u16,
    status: u8,
    config_generation: u8,
    queue_select: u16,
    queue: Queue,
    pub stats: Stats,
    verbose: bool,
}

/// Write `v` little-endian at `at`.
fn put(buf: &mut [u8], at: usize, v: &[u8]) {
    buf[at..at + v.len()].copy_from_slice(v);
}

impl RngDevice {
    pub fn new(verbose: bool) -> Self {
        let mut c = [0u8; CONFIG_SIZE];
        let mut w = [0u8; CONFIG_SIZE];

        put(&mut c, 0x00, &VIRTIO_PCI_VENDOR_ID.to_le_bytes());
        put(&mut c, 0x02, &VIRTIO_PCI_DEVICE_ID_RNG.to_le_bytes());
        // Command: I/O, memory, bus master, INTx disable are writable.
        put(&mut w, 0x04, &0x0407u16.to_le_bytes());
        // Status: capability list.
        put(&mut c, 0x06, &0x0010u16.to_le_bytes());
        // Revision 1 (modern-only virtio device), class "other".
        c[0x08] = 0x01;
        c[0x0b] = 0xff;
        // BAR0: 32-bit non-prefetchable memory. The VMM emulates the BAR registers, so their
        // contents here only describe the BAR type.
        put(&mut w, 0x10, &0xffff_fff0u32.to_le_bytes());
        put(&mut c, 0x2c, &VIRTIO_PCI_VENDOR_ID.to_le_bytes());
        put(&mut c, 0x2e, &0x1100u16.to_le_bytes());
        // Capability list.
        c[0x34] = 0x40;
        // Interrupt line is writable; no interrupt pin: MSI-X only.
        w[0x3c] = 0xff;

        // struct virtio_pci_cap: vndr, next, len, cfg_type, bar, id, padding[2], offset, length
        let virtio_cap = |c: &mut [u8], at: usize, next: u8, len: u8, ty: u8, off: u64, l: u64| {
            c[at] = PCI_CAP_ID_VNDR;
            c[at + 1] = next;
            c[at + 2] = len;
            c[at + 3] = ty;
            c[at + 4] = 0; // BAR0
            put(c, at + 8, &u32::try_from(off).unwrap().to_le_bytes());
            put(c, at + 12, &u32::try_from(l).unwrap().to_le_bytes());
        };
        virtio_cap(
            &mut c,
            0x40,
            0x50,
            16,
            VIRTIO_PCI_CAP_COMMON_CFG,
            COMMON_CFG_OFFSET,
            COMMON_CFG_LEN,
        );
        virtio_cap(
            &mut c,
            0x50,
            0x60,
            16,
            VIRTIO_PCI_CAP_ISR_CFG,
            ISR_OFFSET,
            ISR_LEN,
        );
        // struct virtio_pci_notify_cap: the cap plus notify_off_multiplier, 0 so that every
        // queue is notified at the same address.
        virtio_cap(
            &mut c,
            0x60,
            0x74,
            20,
            VIRTIO_PCI_CAP_NOTIFY_CFG,
            NOTIFY_OFFSET,
            NOTIFY_LEN,
        );
        put(&mut c, 0x70, &0u32.to_le_bytes());
        // MSI-X: table size N-1, table and PBA in BAR0. Enable and function mask are writable.
        c[0x74] = PCI_CAP_ID_MSIX;
        c[0x75] = 0;
        put(&mut c, 0x76, &(MSIX_VECTORS - 1).to_le_bytes());
        w[0x77] = 0xc0;
        put(&mut c, 0x78, &MSIX_TABLE_OFFSET.to_le_bytes());
        put(&mut c, 0x7c, &MSIX_PBA_OFFSET.to_le_bytes());

        RngDevice {
            config: c,
            config_wmask: w,
            memory: GuestMemory::default(),
            irqs: Vec::new(),
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            msix_config: VIRTIO_MSI_NO_VECTOR,
            status: 0,
            config_generation: 0,
            queue_select: 0,
            queue: Queue::new(),
            stats: Stats::default(),
            verbose,
        }
    }

    /// Reset the virtio state, as a driver writing 0 to the device status does.
    fn reset_virtio(&mut self) {
        self.device_feature_select = 0;
        self.driver_feature_select = 0;
        self.driver_features = 0;
        self.msix_config = VIRTIO_MSI_NO_VECTOR;
        self.status = 0;
        self.queue_select = 0;
        self.queue = Queue::new();
    }

    /// Forget the client: its memory, its interrupts, and the device state.
    pub fn disconnect(&mut self) {
        self.memory.clear();
        self.irqs.clear();
        self.reset_virtio();
        // Command register back to its reset value.
        put(&mut self.config, 0x04, &0u16.to_le_bytes());
        self.config[0x77] &= !0xc0;
    }

    fn log(&self, msg: std::fmt::Arguments) {
        if self.verbose {
            eprintln!("vfio-user-rng: {msg}");
        }
    }

    /// The common configuration structure as the driver would read it now.
    fn common_cfg(&self) -> [u8; COMMON_CFG_SIZE] {
        let mut b = [0u8; COMMON_CFG_SIZE];
        let half = |v: u64, select: u32| -> u32 {
            let shifted = match select {
                0 => v,
                1 => v >> 32,
                _ => 0,
            };
            u32::try_from(shifted & 0xffff_ffff).unwrap()
        };
        let features = half(DEVICE_FEATURES, self.device_feature_select);
        let driver_features = half(self.driver_features, self.driver_feature_select);
        put(&mut b, 0x00, &self.device_feature_select.to_le_bytes());
        put(&mut b, 0x04, &features.to_le_bytes());
        put(&mut b, 0x08, &self.driver_feature_select.to_le_bytes());
        put(&mut b, 0x0c, &driver_features.to_le_bytes());
        put(&mut b, 0x10, &self.msix_config.to_le_bytes());
        put(&mut b, 0x12, &1u16.to_le_bytes()); // num_queues
        b[0x14] = self.status;
        b[0x15] = self.config_generation;
        put(&mut b, 0x16, &self.queue_select.to_le_bytes());
        if self.queue_select == 0 {
            let q = &self.queue;
            put(&mut b, 0x18, &q.size.to_le_bytes());
            put(&mut b, 0x1a, &q.msix_vector.to_le_bytes());
            put(&mut b, 0x1c, &u16::from(q.enable).to_le_bytes());
            put(&mut b, 0x1e, &0u16.to_le_bytes()); // queue_notify_off
            put(&mut b, 0x20, &q.desc.to_le_bytes());
            put(&mut b, 0x28, &q.avail.to_le_bytes());
            put(&mut b, 0x30, &q.used.to_le_bytes());
        } else {
            put(&mut b, 0x1a, &VIRTIO_MSI_NO_VECTOR.to_le_bytes());
        }
        b
    }

    fn write_common_cfg(&mut self, offset: u64, data: &[u8]) {
        let Ok(start) = usize::try_from(offset) else {
            return;
        };
        let mut b = self.common_cfg();
        let end = (start + data.len()).min(b.len());
        if start >= end {
            return;
        }
        let before = b;
        b[start..end].copy_from_slice(&data[..end - start]);
        let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
        let u32_at = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
        let u64_at = |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
        let touched = |at: usize, len: usize| start < at + len && at < end;

        if touched(0x00, 4) {
            self.device_feature_select = u32_at(&b, 0x00);
        }
        if touched(0x08, 4) {
            self.driver_feature_select = u32_at(&b, 0x08);
        }
        if touched(0x0c, 4) {
            let v = u64::from(u32_at(&b, 0x0c));
            match self.driver_feature_select {
                0 => self.driver_features = (self.driver_features & !0xffff_ffff) | v,
                1 => self.driver_features = (self.driver_features & 0xffff_ffff) | (v << 32),
                _ => {}
            }
        }
        if touched(0x10, 2) {
            let v = u16_at(&b, 0x10);
            self.msix_config = if v < MSIX_VECTORS {
                v
            } else {
                VIRTIO_MSI_NO_VECTOR
            };
        }
        if touched(0x14, 1) {
            let status = b[0x14];
            if status == 0 {
                self.log(format_args!("driver reset the device"));
                self.reset_virtio();
                return;
            }
            if status & VIRTIO_STATUS_DRIVER_OK != 0 && before[0x14] & VIRTIO_STATUS_DRIVER_OK == 0
            {
                self.log(format_args!(
                    "driver ready: features {:#x}, queue size {} vector {} enabled {}",
                    self.driver_features,
                    self.queue.size,
                    self.queue.msix_vector,
                    self.queue.enable
                ));
            }
            self.status = status;
        }
        if touched(0x16, 2) {
            self.queue_select = u16_at(&b, 0x16);
        }
        if self.queue_select != 0 {
            return;
        }
        let q = &mut self.queue;
        if touched(0x18, 2) {
            let size = u16_at(&b, 0x18);
            if size.is_power_of_two() && size <= QUEUE_SIZE_MAX {
                q.size = size;
            }
        }
        if touched(0x1a, 2) {
            let v = u16_at(&b, 0x1a);
            q.msix_vector = if v < MSIX_VECTORS {
                v
            } else {
                VIRTIO_MSI_NO_VECTOR
            };
        }
        if touched(0x1c, 2) && u16_at(&b, 0x1c) == 1 {
            q.enable = true;
            q.next_avail = 0;
            q.next_used = 0;
        }
        if touched(0x20, 8) {
            q.desc = u64_at(&b, 0x20);
        }
        if touched(0x28, 8) {
            q.avail = u64_at(&b, 0x28);
        }
        if touched(0x30, 8) {
            q.used = u64_at(&b, 0x30);
        }
    }

    /// Fill every available buffer with random bytes and signal the queue's vector.
    fn process_queue(&mut self) {
        self.stats.notifications += 1;
        if self.status & VIRTIO_STATUS_DRIVER_OK == 0 || !self.queue.enable {
            return;
        }
        let q = self.queue.clone();
        let mem = &self.memory;
        let Some(avail_idx) = mem.read_u16(q.avail + 2) else {
            self.log(format_args!("avail ring at {:#x} is not mapped", q.avail));
            return;
        };
        // Read descriptors only after reading the index that made them available.
        fence(Ordering::Acquire);

        let mut next_avail = q.next_avail;
        let mut next_used = q.next_used;
        let mut buffers = 0u64;
        let mut bytes = 0u64;
        while next_avail != avail_idx {
            let slot = u64::from(next_avail % q.size);
            let Some(head) = mem.read_u16(q.avail + 4 + 2 * slot) else {
                break;
            };
            let mut written = 0u32;
            let mut index = head;
            // A chain is at most `size` descriptors long; anything longer loops.
            for _ in 0..q.size {
                if index >= q.size {
                    break;
                }
                let d = q.desc + 16 * u64::from(index);
                let (Some(addr), Some(len), Some(flags), Some(next)) = (
                    mem.read_u64(d),
                    mem.read_u32(d + 8),
                    mem.read_u16(d + 12),
                    mem.read_u16(d + 14),
                ) else {
                    break;
                };
                if flags & VIRTQ_DESC_F_WRITE != 0 {
                    let len = len.min(MAX_BYTES_PER_BUFFER - written);
                    if mem.fill_random(addr, len as usize).is_some() {
                        written += len;
                    }
                }
                if flags & VIRTQ_DESC_F_NEXT == 0 || written == MAX_BYTES_PER_BUFFER {
                    break;
                }
                index = next;
            }
            let used_slot = q.used + 4 + 8 * u64::from(next_used % q.size);
            mem.write_u32(used_slot, u32::from(head));
            mem.write_u32(used_slot + 4, written);
            next_used = next_used.wrapping_add(1);
            next_avail = next_avail.wrapping_add(1);
            buffers += 1;
            bytes += u64::from(written);
        }
        if buffers == 0 {
            return;
        }
        // The used elements must be visible before the index that publishes them.
        fence(Ordering::Release);
        mem.write_u16(q.used + 2, next_used);
        fence(Ordering::SeqCst);

        self.queue.next_avail = next_avail;
        self.queue.next_used = next_used;
        self.stats.buffers += buffers;
        self.stats.bytes += bytes;

        let no_interrupt = mem
            .read_u16(q.avail)
            .is_some_and(|f| f & VIRTQ_AVAIL_F_NO_INTERRUPT != 0);
        if !no_interrupt {
            self.signal(q.msix_vector);
        }
    }

    fn signal(&mut self, vector: u16) {
        let Some(Some(irq)) = self.irqs.get_mut(usize::from(vector)) else {
            return;
        };
        if let Err(err) = irq.write_all(&1u64.to_le_bytes()) {
            eprintln!("vfio-user-rng: signalling vector {vector}: {err}");
            return;
        }
        self.stats.interrupts += 1;
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = usize::try_from(offset)
                .ok()
                .and_then(|o| self.config.get(o + i))
                .copied()
                .unwrap_or(0);
        }
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        for (i, byte) in data.iter().enumerate() {
            let Some(at) = usize::try_from(offset).ok().map(|o| o + i) else {
                return;
            };
            if at >= CONFIG_SIZE {
                return;
            }
            let mask = self.config_wmask[at];
            self.config[at] = (self.config[at] & !mask) | (byte & mask);
        }
    }

    fn read_bar0(&mut self, offset: u64, data: &mut [u8]) {
        data.fill(0);
        let len = data.len() as u64;
        if offset + len <= COMMON_CFG_OFFSET + COMMON_CFG_LEN {
            let cfg = self.common_cfg();
            let start = usize::try_from(offset - COMMON_CFG_OFFSET).unwrap();
            data.copy_from_slice(&cfg[start..start + data.len()]);
        }
        // ISR (no INTx, so never set), notify and the PBA all read as zero.
    }

    fn write_bar0(&mut self, offset: u64, data: &[u8]) {
        if offset < COMMON_CFG_OFFSET + COMMON_CFG_LEN {
            self.write_common_cfg(offset - COMMON_CFG_OFFSET, data);
        } else if (NOTIFY_OFFSET..NOTIFY_OFFSET + NOTIFY_LEN).contains(&offset) {
            self.process_queue();
        }
    }
}

impl ServerBackend for RngDevice {
    fn region_read(
        &mut self,
        region: u32,
        offset: u64,
        data: &mut [u8],
    ) -> Result<(), std::io::Error> {
        // Never fail: an error reply carries no data, which the client would wait for.
        match region {
            VFIO_PCI_CONFIG_REGION_INDEX => self.read_config(offset, data),
            VFIO_PCI_BAR0_REGION_INDEX => self.read_bar0(offset, data),
            _ => data.fill(0xff),
        }
        Ok(())
    }

    fn region_write(
        &mut self,
        region: u32,
        offset: u64,
        data: &[u8],
    ) -> Result<(), std::io::Error> {
        match region {
            VFIO_PCI_CONFIG_REGION_INDEX => self.write_config(offset, data),
            VFIO_PCI_BAR0_REGION_INDEX => self.write_bar0(offset, data),
            _ => {}
        }
        Ok(())
    }

    fn dma_map(
        &mut self,
        flags: DmaMapFlags,
        offset: u64,
        address: u64,
        size: u64,
        fd: Option<File>,
    ) -> Result<(), std::io::Error> {
        let fd = fd.ok_or(std::io::ErrorKind::InvalidInput)?;
        self.memory.map(address, size, &fd, offset)?;
        self.log(format_args!(
            "dma_map {flags:?} [{address:#x}..{:#x}] at offset {offset:#x}, {:#x} bytes mapped",
            address + size,
            self.memory.mapped_bytes()
        ));
        Ok(())
    }

    fn dma_unmap(
        &mut self,
        _flags: DmaUnmapFlags,
        address: u64,
        size: u64,
    ) -> Result<(), std::io::Error> {
        self.memory.unmap(address, size);
        Ok(())
    }

    fn reset(&mut self) -> Result<(), std::io::Error> {
        self.log(format_args!("device reset"));
        self.reset_virtio();
        Ok(())
    }

    fn set_irqs(
        &mut self,
        index: u32,
        flags: u32,
        start: u32,
        count: u32,
        fds: Vec<File>,
    ) -> Result<(), std::io::Error> {
        if index != VFIO_PCI_MSIX_IRQ_INDEX || flags & VFIO_IRQ_SET_ACTION_TRIGGER == 0 {
            return Ok(());
        }
        let start = start as usize;
        let count = count as usize;
        if self.irqs.len() < usize::from(MSIX_VECTORS) {
            self.irqs.resize_with(usize::from(MSIX_VECTORS), || None);
        }
        if flags & VFIO_IRQ_SET_DATA_EVENTFD != 0 {
            for (i, fd) in fds.into_iter().enumerate().take(count) {
                if let Some(slot) = self.irqs.get_mut(start + i) {
                    *slot = Some(fd);
                }
            }
        } else if flags & VFIO_IRQ_SET_DATA_NONE != 0 && count == 0 {
            self.irqs.iter_mut().for_each(|irq| *irq = None);
        }
        self.log(format_args!(
            "set_irqs: {} of {MSIX_VECTORS} MSI-X vectors have an eventfd",
            self.irqs.iter().filter(|i| i.is_some()).count()
        ));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_u16(d: &mut RngDevice, region: u32, offset: u64) -> u16 {
        let mut b = [0u8; 2];
        d.region_read(region, offset, &mut b).unwrap();
        u16::from_le_bytes(b)
    }

    #[test]
    fn test_config_space() {
        let mut d = RngDevice::new(false);
        let cfg = VFIO_PCI_CONFIG_REGION_INDEX;
        assert_eq!(read_u16(&mut d, cfg, 0), VIRTIO_PCI_VENDOR_ID);
        assert_eq!(read_u16(&mut d, cfg, 2), VIRTIO_PCI_DEVICE_ID_RNG);

        // Walk the capability list.
        let mut caps = Vec::new();
        let mut next = d.config[0x34];
        while next != 0 {
            let at = usize::from(next);
            caps.push((d.config[at], d.config[at + 3]));
            next = d.config[at + 1];
        }
        assert_eq!(
            caps,
            vec![
                (PCI_CAP_ID_VNDR, VIRTIO_PCI_CAP_COMMON_CFG),
                (PCI_CAP_ID_VNDR, VIRTIO_PCI_CAP_ISR_CFG),
                (PCI_CAP_ID_VNDR, VIRTIO_PCI_CAP_NOTIFY_CFG),
                (PCI_CAP_ID_MSIX, 0),
            ]
        );

        // Only writable bits change.
        d.region_write(cfg, 4, &0xffffu16.to_le_bytes()).unwrap();
        assert_eq!(read_u16(&mut d, cfg, 4), 0x0407);
        d.region_write(cfg, 0, &0u16.to_le_bytes()).unwrap();
        assert_eq!(read_u16(&mut d, cfg, 0), VIRTIO_PCI_VENDOR_ID);
        // MSI-X enable.
        d.region_write(cfg, 0x76, &0xffffu16.to_le_bytes()).unwrap();
        assert_eq!(read_u16(&mut d, cfg, 0x76), 0xc000 | (MSIX_VECTORS - 1));
        // Past the end reads as zero.
        assert_eq!(read_u16(&mut d, cfg, 0x100), 0);
    }

    #[test]
    fn test_feature_negotiation_and_reset() {
        let mut d = RngDevice::new(false);
        let bar = VFIO_PCI_BAR0_REGION_INDEX;
        let mut b = [0u8; 4];
        d.region_write(bar, 0x00, &1u32.to_le_bytes()).unwrap();
        d.region_read(bar, 0x04, &mut b).unwrap();
        assert_eq!(u32::from_le_bytes(b), 1); // VERSION_1 is bit 32

        d.region_write(bar, 0x08, &1u32.to_le_bytes()).unwrap();
        d.region_write(bar, 0x0c, &1u32.to_le_bytes()).unwrap();
        assert_eq!(d.driver_features, VIRTIO_F_VERSION_1);

        // Queue address, written in two halves as Linux does.
        d.region_write(bar, 0x20, &0x1234_5000u32.to_le_bytes())
            .unwrap();
        d.region_write(bar, 0x24, &0x1u32.to_le_bytes()).unwrap();
        assert_eq!(d.queue.desc, 0x1_1234_5000);
        d.region_write(bar, 0x1a, &1u16.to_le_bytes()).unwrap();
        assert_eq!(d.queue.msix_vector, 1);
        d.region_write(bar, 0x1a, &7u16.to_le_bytes()).unwrap();
        assert_eq!(d.queue.msix_vector, VIRTIO_MSI_NO_VECTOR);

        d.region_write(bar, 0x14, &[0x0f]).unwrap();
        assert_eq!(d.status, 0x0f);
        d.region_write(bar, 0x14, &[0]).unwrap();
        assert_eq!(d.status, 0);
        assert_eq!(d.driver_features, 0);
        assert_eq!(d.queue.desc, 0);
    }
}
