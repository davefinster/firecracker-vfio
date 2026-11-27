// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The ways a passthrough device can be reached.
//!
//! [`super::VfioDevice`] emulates the parts of a PCI device which the VMM has to own (the BAR
//! registers, the MSI-X table, masked capabilities) and forwards everything else to the device.
//! The device is either a host PCI device bound to the kernel's `vfio-pci` driver, or a device
//! emulated by another process and reached over a vfio-user socket. [`VfioBackend`] is what the
//! two have in common.

use std::os::fd::{AsRawFd, RawFd};

use vfio_bindings::bindings::vfio::VFIO_PCI_MSIX_IRQ_INDEX;
use vmm_sys_util::eventfd::EventFd;

use super::{InternalVfioDevice, VfioError, VfioRegionInfoCap};

/// What the VMM needs to know about one region of a device to place and map it.
#[derive(Debug, Default)]
pub struct VfioRegionDesc {
    /// `VFIO_REGION_INFO_FLAG_*` flags of the region. `VFIO_REGION_INFO_FLAG_MMAP` is only set
    /// when `mmap` is `Some`.
    pub flags: u32,
    /// Size of the region in bytes.
    pub size: u64,
    /// File and offset in it which `mmap`s the start of the region.
    pub mmap: Option<(RawFd, u64)>,
    /// Region capabilities.
    pub caps: Vec<VfioRegionInfoCap>,
}

/// An eventfd that KVM signals, instead of exiting to the VMM, when the guest writes to part of a
/// BAR: a doorbell the device wants to hear about without a round trip.
#[derive(Debug)]
pub struct VfioIoEvent<'a> {
    /// The BAR
    pub bar: u8,
    /// Offset of the part in the BAR
    pub offset: u64,
    /// Only writes of this value, as wide as the write, signal the eventfd.
    pub datamatch: Option<(u64, u64)>,
    /// The eventfd
    pub fd: &'a EventFd,
}

/// Access to a passthrough device, whichever way it is reached.
///
/// Accesses do not fail: like a device behind a PCI bus, a device which cannot be reached reads
/// as all ones and ignores writes. The backends log what went wrong.
pub trait VfioBackend: Send {
    /// Read `data.len()` bytes at `offset` of region `index`.
    fn region_read(&self, index: u32, data: &mut [u8], offset: u64);
    /// Write `data` at `offset` of region `index`.
    fn region_write(&self, index: u32, data: &[u8], offset: u64);
    /// Size of region `index`, 0 when the device has no such region.
    fn region_size(&self, index: u32) -> u64;
    /// Everything about region `index` needed to place and map it.
    fn region_desc(&self, index: u32) -> VfioRegionDesc;
    /// Number of MSI-X interrupts the device has.
    fn msix_irq_count(&self) -> u32;
    /// Have the device signal MSI-X vector `i` by writing to `fds[i]`.
    fn enable_msix(&self, fds: &[&EventFd]) -> Result<(), VfioError>;
    /// Reset the device, if it supports being reset.
    fn reset(&self);
    /// Whether this is a host device bound to the kernel's `vfio-pci` driver, so that it DMAs
    /// through the VFIO container's IOMMU mappings.
    fn is_kernel(&self) -> bool;
    /// eventfds to signal on guest writes to parts of BARs.
    fn io_events(&self) -> Vec<VfioIoEvent<'_>> {
        Vec::new()
    }
}

impl VfioBackend for InternalVfioDevice {
    fn region_read(&self, index: u32, data: &mut [u8], offset: u64) {
        InternalVfioDevice::region_read(self, index, data, offset);
    }

    fn region_write(&self, index: u32, data: &[u8], offset: u64) {
        InternalVfioDevice::region_write(self, index, data, offset);
    }

    fn region_size(&self, index: u32) -> u64 {
        self.get_region_size(index)
    }

    fn region_desc(&self, index: u32) -> VfioRegionDesc {
        // The kernel exposes every region at its own offset of the device fd.
        VfioRegionDesc {
            flags: self.get_region_flags(index),
            size: self.get_region_size(index),
            mmap: Some((self.as_raw_fd(), self.get_region_offset(index))),
            caps: self.get_region_caps(index),
        }
    }

    fn msix_irq_count(&self) -> u32 {
        self.get_irq_info(VFIO_PCI_MSIX_IRQ_INDEX)
            .map_or(0, |info| info.count)
    }

    fn enable_msix(&self, fds: &[&EventFd]) -> Result<(), VfioError> {
        Ok(InternalVfioDevice::enable_msix(self, fds.to_vec())?)
    }

    fn reset(&self) {
        InternalVfioDevice::reset(self);
    }

    fn is_kernel(&self) -> bool {
        true
    }
}
