//! Owned host mapping of one guest RAM backing region.

use core::sync::atomic::{AtomicU8, Ordering};
use std::os::fd::AsRawFd;
use std::sync::Arc;

use rvisor_kernel_core::{PlatformError, RegionId};

use crate::host::BackingRegistry;

use super::sys::{
    MAP_FAILED, MAP_SHARED, PROT_READ, PROT_WRITE, errno_to_platform_error, last_errno, mmap,
    unmap_ram,
};

pub(super) struct RamMapping {
    base: *mut u8,
    len: usize,
}

impl Drop for RamMapping {
    fn drop(&mut self) {
        unmap_ram(self.base as usize, self.len);
    }
}

// SAFETY: The `MAP_SHARED` mapping is kept mapped for the lifetime of the
// `Arc<RamMapping>` and is written concurrently by the guest. Every host access
// uses `AtomicU8` (same size and alignment as `u8`) with `Ordering::Relaxed`
// within bounds, so concurrent writes yield some byte value rather than
// undefined behaviour.
unsafe impl Send for RamMapping {}
// SAFETY: Same invariant as `Send` above: the `MAP_SHARED` mapping stays mapped
// for the lifetime of the `Arc`, and all host accesses use bounds-checked
// `AtomicU8` operations with `Ordering::Relaxed`, preventing data races across
// host threads and the guest.
unsafe impl Sync for RamMapping {}

/// One region of guest RAM, mapped into this process. All access is
/// bounds-checked and performed through relaxed byte atomics without forming
/// plain Rust references into guest memory.
pub struct GuestRam {
    mapping: Arc<RamMapping>,
}

const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<GuestRam>;
    assert!(core::mem::size_of::<AtomicU8>() == 1);
    assert!(core::mem::align_of::<AtomicU8>() == 1);
};

impl GuestRam {
    /// Maps the whole of `region`, which must be a shareable backing region
    /// registered in `registry`.
    pub fn map(registry: &BackingRegistry, region: RegionId) -> Result<Self, PlatformError> {
        let page_size = crate::sys::host_page_size();
        let (dup_fd, len, fd_offset) = registry
            .dup_shared_memfd(region)
            .ok_or(PlatformError::InvalidArgument)?;
        if len == 0 || !len.is_multiple_of(page_size) || !fd_offset.is_multiple_of(page_size as u64)
        {
            return Err(PlatformError::InvalidArgument);
        }

        let file_off = i64::try_from(fd_offset).map_err(|_| PlatformError::InvalidArgument)?;
        let end = fd_offset
            .checked_add(len as u64)
            .ok_or(PlatformError::InvalidArgument)?;
        i64::try_from(end).map_err(|_| PlatformError::InvalidArgument)?;

        let file = std::fs::File::from(dup_fd);
        let meta = file.metadata().map_err(|e| {
            e.raw_os_error()
                .map_or(PlatformError::InvalidArgument, errno_to_platform_error)
        })?;
        if meta.len() < end {
            return Err(PlatformError::InvalidArgument);
        }

        // SAFETY: `file` owns a valid duplicated `SharedMemfd` descriptor of at
        // least `fd_offset + len` bytes, `len` is non-zero and page-aligned,
        // and `file_off` is non-negative and page-aligned.
        let ptr = unsafe {
            mmap(
                core::ptr::null_mut(),
                len,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                file.as_raw_fd(),
                file_off,
            )
        };
        if ptr == MAP_FAILED {
            return Err(errno_to_platform_error(last_errno()));
        }

        Ok(Self {
            mapping: Arc::new(RamMapping {
                base: ptr.cast::<u8>(),
                len,
            }),
        })
    }

    /// Returns the mapped length in bytes.
    #[inline]
    pub fn len(&self) -> u64 {
        self.mapping.len as u64
    }

    /// Returns `true` if the mapped region has zero length.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.mapping.len == 0
    }

    /// Copies `out.len()` bytes starting at `offset` out of guest RAM.
    pub fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), PlatformError> {
        let len = u64::try_from(out.len()).map_err(|_| PlatformError::InvalidArgument)?;
        let end = offset
            .checked_add(len)
            .ok_or(PlatformError::InvalidArgument)?;
        if end > self.len() {
            return Err(PlatformError::InvalidArgument);
        }
        if out.is_empty() {
            return Ok(());
        }
        let off = usize::try_from(offset).map_err(|_| PlatformError::InvalidArgument)?;
        // SAFETY: `self.mapping.base` points to a `MAP_SHARED` mapping of
        // `self.mapping.len` bytes kept mapped for the lifetime of the `Arc`,
        // and `off + out.len() <= self.mapping.len`. `AtomicU8` has the size
        // and alignment of `u8`; loading each byte with `Ordering::Relaxed`
        // makes a concurrent write by the guest or another thread yield some
        // byte value rather than undefined behaviour.
        unsafe {
            let src = self.mapping.base.add(off);
            for (i, dst) in out.iter_mut().enumerate() {
                *dst = AtomicU8::from_ptr(src.add(i)).load(Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// Copies `data` into guest RAM starting at `offset`.
    pub fn write(&self, offset: u64, data: &[u8]) -> Result<(), PlatformError> {
        let len = u64::try_from(data.len()).map_err(|_| PlatformError::InvalidArgument)?;
        let end = offset
            .checked_add(len)
            .ok_or(PlatformError::InvalidArgument)?;
        if end > self.len() {
            return Err(PlatformError::InvalidArgument);
        }
        if data.is_empty() {
            return Ok(());
        }
        let off = usize::try_from(offset).map_err(|_| PlatformError::InvalidArgument)?;
        // SAFETY: `self.mapping.base` points to a writable `MAP_SHARED` mapping
        // of `self.mapping.len` bytes kept mapped for the lifetime of the `Arc`,
        // and `off + data.len() <= self.mapping.len`. `AtomicU8` has the size
        // and alignment of `u8`; storing each byte with `Ordering::Relaxed`
        // makes a concurrent access by the guest or another thread yield some
        // byte value rather than undefined behaviour.
        unsafe {
            let dst = self.mapping.base.add(off);
            for (i, &byte) in data.iter().enumerate() {
                AtomicU8::from_ptr(dst.add(i)).store(byte, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    #[inline]
    pub(super) fn userspace_addr(&self) -> u64 {
        self.mapping.base as usize as u64
    }

    #[inline]
    pub(super) fn clone_mapping(&self) -> Arc<RamMapping> {
        Arc::clone(&self.mapping)
    }

    #[cfg(all(test, target_arch = "x86_64"))]
    pub(super) fn downgrade_mapping(&self) -> std::sync::Weak<RamMapping> {
        Arc::downgrade(&self.mapping)
    }
}
