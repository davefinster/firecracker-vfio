// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Guest memory as the client shares it: one shared mapping per `DMA_MAP` request.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::ptr::NonNull;

/// One `DMA_MAP`ped range of guest memory, mapped into this process.
#[derive(Debug)]
struct Mapping {
    gpa: u64,
    size: u64,
    host: NonNull<u8>,
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `host` and `size` are those of a successful mmap, unmapped only here.
        unsafe {
            libc::munmap(
                self.host.as_ptr().cast(),
                usize::try_from(self.size).unwrap(),
            );
        }
    }
}

/// The parts of guest memory the client has given the device access to.
#[derive(Debug, Default)]
pub struct GuestMemory {
    mappings: Vec<Mapping>,
}

impl GuestMemory {
    /// Map `size` bytes of `file` at `offset` as guest physical addresses `gpa..gpa + size`.
    pub fn map(&mut self, gpa: u64, size: u64, file: &File, offset: u64) -> std::io::Result<()> {
        let len = usize::try_from(size).map_err(|_| std::io::ErrorKind::InvalidInput)?;
        let offset = libc::off_t::try_from(offset).map_err(|_| std::io::ErrorKind::InvalidInput)?;
        if len == 0 || gpa.checked_add(size).is_none() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        // SAFETY: a fresh shared mapping of a file the client handed over; the result is
        // checked before use.
        let host = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                offset,
            )
        };
        if host == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        self.mappings.push(Mapping {
            gpa,
            size,
            host: NonNull::new(host.cast()).unwrap(),
        });
        Ok(())
    }

    /// Drop the mappings which lie inside `gpa..gpa + size`.
    pub fn unmap(&mut self, gpa: u64, size: u64) {
        let end = gpa.saturating_add(size);
        self.mappings
            .retain(|m| !(gpa <= m.gpa && m.gpa + m.size <= end));
    }

    /// Drop all mappings.
    pub fn clear(&mut self) {
        self.mappings.clear();
    }

    /// Total number of bytes mapped.
    pub fn mapped_bytes(&self) -> u64 {
        self.mappings.iter().map(|m| m.size).sum()
    }

    /// Host address of `gpa..gpa + len`, if all of it is inside one mapping.
    fn host_range(&self, gpa: u64, len: usize) -> Option<*mut u8> {
        let len = u64::try_from(len).ok()?;
        let end = gpa.checked_add(len)?;
        let m = self
            .mappings
            .iter()
            .find(|m| m.gpa <= gpa && end <= m.gpa + m.size)?;
        let offset = usize::try_from(gpa - m.gpa).ok()?;
        // SAFETY: `offset + len` is inside the mapping, checked above.
        Some(unsafe { m.host.as_ptr().add(offset) })
    }

    /// Copy guest memory at `gpa` into `buf`.
    pub fn read(&self, gpa: u64, buf: &mut [u8]) -> Option<()> {
        let src = self.host_range(gpa, buf.len())?;
        // SAFETY: `src..src + buf.len()` is mapped. The guest may be writing it at the same time;
        // the bytes are only interpreted after being copied out.
        unsafe { std::ptr::copy_nonoverlapping(src, buf.as_mut_ptr(), buf.len()) };
        Some(())
    }

    /// Copy `buf` into guest memory at `gpa`.
    pub fn write(&self, gpa: u64, buf: &[u8]) -> Option<()> {
        let dst = self.host_range(gpa, buf.len())?;
        // SAFETY: `dst..dst + buf.len()` is mapped and writable.
        unsafe { std::ptr::copy_nonoverlapping(buf.as_ptr(), dst, buf.len()) };
        Some(())
    }

    /// Fill `len` bytes of guest memory at `gpa` with random bytes.
    pub fn fill_random(&self, gpa: u64, len: usize) -> Option<()> {
        let dst = self.host_range(gpa, len)?;
        let mut filled = 0;
        while filled < len {
            // SAFETY: `dst + filled..dst + len` is mapped and writable.
            let ret = unsafe { libc::getrandom(dst.add(filled).cast(), len - filled, 0) };
            if ret < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return None;
            }
            filled += usize::try_from(ret).unwrap();
        }
        Some(())
    }

    pub fn read_u16(&self, gpa: u64) -> Option<u16> {
        let mut b = [0; 2];
        self.read(gpa, &mut b)?;
        Some(u16::from_le_bytes(b))
    }

    pub fn read_u32(&self, gpa: u64) -> Option<u32> {
        let mut b = [0; 4];
        self.read(gpa, &mut b)?;
        Some(u32::from_le_bytes(b))
    }

    pub fn read_u64(&self, gpa: u64) -> Option<u64> {
        let mut b = [0; 8];
        self.read(gpa, &mut b)?;
        Some(u64::from_le_bytes(b))
    }

    pub fn write_u16(&self, gpa: u64, v: u16) -> Option<()> {
        self.write(gpa, &v.to_le_bytes())
    }

    pub fn write_u32(&self, gpa: u64, v: u32) -> Option<()> {
        self.write(gpa, &v.to_le_bytes())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn memfd(size: usize) -> File {
        // SAFETY: plain memfd_create with a valid name.
        let fd = unsafe { libc::memfd_create(c"test".as_ptr(), 0) };
        assert!(fd >= 0);
        // SAFETY: fd is a freshly created, owned file descriptor.
        let mut file = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
        file.write_all(&vec![0u8; size]).unwrap();
        file
    }

    #[test]
    fn test_map_read_write() {
        let file = memfd(0x3000);
        let mut mem = GuestMemory::default();
        mem.map(0x10_0000, 0x2000, &file, 0x1000).unwrap();
        assert_eq!(mem.mapped_bytes(), 0x2000);

        mem.write_u32(0x10_0010, 0xdead_beef).unwrap();
        assert_eq!(mem.read_u32(0x10_0010), Some(0xdead_beef));
        assert_eq!(mem.read_u16(0x10_0012), Some(0xdead));

        // Outside the mapping, or straddling its end.
        assert_eq!(mem.read_u32(0xf_fffc), None);
        assert_eq!(mem.read_u32(0x10_1ffe), None);
        assert_eq!(mem.read_u32(0x10_2000), None);

        mem.fill_random(0x10_0100, 0x100).unwrap();
        mem.unmap(0x10_0000, 0x2000);
        assert_eq!(mem.mapped_bytes(), 0);
        assert_eq!(mem.read_u32(0x10_0010), None);
    }
}
