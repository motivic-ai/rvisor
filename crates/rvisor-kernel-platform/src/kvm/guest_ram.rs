//! Owned host mapping of one guest RAM backing region.

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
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
    written: Box<[AtomicU64]>,
}

impl RamMapping {
    #[inline]
    pub(super) fn len(&self) -> u64 {
        self.len as u64
    }

    #[inline]
    pub(super) fn userspace_addr(&self) -> u64 {
        self.base as usize as u64
    }

    pub(crate) fn take_written(&self, mut f: impl FnMut(u64)) {
        for (word_idx, word) in self.written.iter().enumerate() {
            if word.load(Ordering::SeqCst) == 0 {
                continue;
            }
            let mut bits = word.swap(0, Ordering::SeqCst);
            let base_page = (word_idx as u64) * 64;
            while bits != 0 {
                let bit = bits.trailing_zeros() as u64;
                f(base_page + bit);
                bits &= bits - 1;
            }
        }
    }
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

        let num_pages = len / page_size;
        let num_words = num_pages.div_ceil(64);
        let written: Box<[AtomicU64]> = (0..num_words).map(|_| AtomicU64::new(0)).collect();

        Ok(Self {
            mapping: Arc::new(RamMapping {
                base: ptr.cast::<u8>(),
                len,
                written,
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
        self.mark_written(off, data.len());
        Ok(())
    }

    // Unconditional SeqCst fetch_or (no pre-check, no tracking flag): testing a flag after storing
    // data races with clearing it before reading data (store buffering) and can lose the mark.
    fn mark_written(&self, offset: usize, len: usize) {
        if len == 0 {
            return;
        }
        let page_size = crate::sys::host_page_size();
        let first_page = offset / page_size;
        let last_page = (offset + len - 1) / page_size;
        let first_word = first_page / 64;
        let last_word = last_page / 64;
        for word_idx in first_word..=last_word {
            let lo = if word_idx == first_word {
                first_page % 64
            } else {
                0
            };
            let hi = if word_idx == last_word {
                last_page % 64
            } else {
                63
            };
            let count = hi - lo + 1;
            let mask = if count == 64 {
                u64::MAX
            } else {
                ((1u64 << count) - 1) << lo
            };
            self.mapping.written[word_idx].fetch_or(mask, Ordering::SeqCst);
        }
    }

    #[inline]
    pub(super) fn userspace_addr(&self) -> u64 {
        self.mapping.userspace_addr()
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

#[cfg(test)]
mod tests {
    use rvisor_kernel_core::Host;

    use crate::host::LinuxHost;

    use super::*;

    fn alloc_ram(pages: usize) -> (LinuxHost, rvisor_kernel_core::HostRegion, GuestRam) {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host
            .alloc_backing(pages * crate::sys::host_page_size())
            .expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        (host, region, ram)
    }

    fn drain(ram: &GuestRam) -> Vec<u64> {
        let mut out = Vec::new();
        ram.mapping.take_written(|p| out.push(p));
        out
    }

    #[test]
    fn mark_written_first_and_last_page() {
        let ps = crate::sys::host_page_size();
        let (host, region, ram) = alloc_ram(10);

        ram.mark_written(0, 1);
        ram.mark_written(10 * ps - 1, 1);
        assert_eq!(drain(&ram), vec![0, 9]);
        assert!(drain(&ram).is_empty());

        let mut buf = vec![0u8; 2 * ps];
        ram.read(0, &mut buf).expect("read");
        assert!(drain(&ram).is_empty());

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn mark_written_range_over_64_pages() {
        let ps = crate::sys::host_page_size();
        let (host, region, ram) = alloc_ram(135);

        ram.mark_written(3 * ps + 17, 130 * ps);
        let expected: Vec<u64> = (3..=133).collect();
        assert_eq!(drain(&ram), expected);
        assert!(drain(&ram).is_empty());

        ram.mark_written(0, 64 * ps);
        assert_eq!(drain(&ram), (0..64).collect::<Vec<u64>>());

        ram.mark_written(0, 65 * ps);
        assert_eq!(drain(&ram), (0..65).collect::<Vec<u64>>());

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn mark_written_zero_length() {
        let ps = crate::sys::host_page_size();
        let (host, region, ram) = alloc_ram(4);

        ram.mark_written(0, 0);
        ram.mark_written(ps, 0);
        ram.mark_written(4 * ps, 0);
        ram.write(0, &[]).expect("empty write");
        assert!(drain(&ram).is_empty());

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn mark_written_non_multiple_of_64_pages() {
        let ps = crate::sys::host_page_size();
        for pages in [1usize, 5, 63, 65, 130] {
            let (host, region, ram) = alloc_ram(pages);
            ram.mark_written(0, pages * ps);
            assert_eq!(drain(&ram), (0..pages as u64).collect::<Vec<u64>>());
            assert!(drain(&ram).is_empty());

            if pages >= 65 {
                ram.mark_written(63 * ps + ps - 1, 2);
                assert_eq!(drain(&ram), vec![63, 64]);
            }

            drop(ram);
            host.release_region(region.id).expect("release_region");
        }
    }
}
