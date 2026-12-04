//! Selective 2 MiB transparent hugepage (`MADV_HUGEPAGE` / `MADV_COLLAPSE`)
//! helpers and dense slab allocation methods for [`LinuxHost`].
//!
//! Default [`rvisor_kernel_core::Host`] allocation paths keep `MADV_NOHUGEPAGE`
//! so sparse 4 KiB sandboxes incur zero RSS or `dirty_pages` inflation. The
//! opt-in dense slab methods here are intended for large, known-dense regions
//! (such as bulk memory slabs) where 2 MiB mappings reduce page-fault overhead
//! and dTLB pressure.

#[cfg(test)]
#[path = "hugepage_test.rs"]
mod tests;

use std::sync::{Arc, Mutex};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED, PROT_NONE, PROT_READ, PROT_WRITE,
};
use rvisor_kernel_core::{HostError, HostRegion, RegionId};

use crate::sys;

use super::super::{BackingEntry, BackingRegistry, OwnedFd, RegionKind};
use super::{LinuxHost, OwnedRegion, errno_to_host};

/// Standard 2 MiB transparent hugepage size on Linux x86-64 and arm64 (4 KiB base pages).
pub const HUGE_PAGE_SIZE: usize = 2 * 1024 * 1024;

/// Outcome of a hugepage `madvise` request on a [`LinuxHost`] region.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum HugepageAdvice {
    /// `MADV_HUGEPAGE` was accepted by the kernel for the requested range.
    Advised,
    /// `MADV_COLLAPSE` synchronously collapsed the requested range into 2 MiB hugepages.
    Collapsed,
    /// The kernel does not support this hugepage advice (`EINVAL` / `EOPNOTSUPP` / `ENOSYS`).
    Unsupported,
    /// The requested range was empty or not 2 MiB-aligned in virtual address or length.
    Unaligned,
}

/// Map `len` bytes with `prot`, `flags`, `fd`, and `offset` at a virtual address
/// guaranteed to be aligned to [`HUGE_PAGE_SIZE`].
///
/// Reserves a `PROT_NONE` anonymous window of `len + HUGE_PAGE_SIZE` bytes,
/// replaces the 2 MiB-aligned subrange atomically with `MAP_FIXED`, and unmaps
/// the unused head and tail guard slices. On any error, the entire reservation
/// is unmapped so no virtual address space leaks.
pub(crate) fn mmap_aligned_2m(
    len: usize,
    prot: usize,
    flags: usize,
    fd: i32,
    offset: u64,
) -> Result<usize, i32> {
    if len == 0 {
        return Err(Errno::EINVAL.raw());
    }
    let reserve_len = len.checked_add(HUGE_PAGE_SIZE).ok_or(Errno::ENOMEM.raw())?;

    // SAFETY: `addr == 0` requests a fresh `PROT_NONE` anonymous VA reservation.
    let raw = unsafe {
        sys::mmap(
            0,
            reserve_len,
            PROT_NONE as usize,
            (MAP_PRIVATE | MAP_ANONYMOUS) as usize,
            -1,
            0,
        )
    }?;

    let aligned = match raw.checked_next_multiple_of(HUGE_PAGE_SIZE) {
        Some(addr) => addr,
        None => {
            // SAFETY: `raw..raw + reserve_len` was just mapped above.
            let _ = unsafe { sys::munmap(raw, reserve_len) };
            return Err(Errno::ENOMEM.raw());
        }
    };

    let head = aligned - raw;
    let tail_start = aligned + len;
    let tail = (raw + reserve_len) - tail_start;

    // SAFETY: `[aligned, aligned + len)` lies wholly within the `PROT_NONE`
    // reservation `[raw, raw + reserve_len)` owned exclusively by this call, so
    // `MAP_FIXED` atomically replaces only our own reservation.
    let mapped = unsafe { sys::mmap(aligned, len, prot, flags | (MAP_FIXED as usize), fd, offset) };
    let base = match mapped {
        Ok(base) => base,
        Err(errno) => {
            // SAFETY: `MAP_FIXED` failed, so `[raw, raw + reserve_len)` is still
            // our intact reservation; release all of it.
            let _ = unsafe { sys::munmap(raw, reserve_len) };
            return Err(errno);
        }
    };

    if head > 0 {
        // SAFETY: `[raw, aligned)` is our unused `PROT_NONE` prefix.
        let _ = unsafe { sys::munmap(raw, head) };
    }
    if tail > 0 {
        // SAFETY: `[aligned + len, raw + reserve_len)` is our unused `PROT_NONE` suffix.
        let _ = unsafe { sys::munmap(tail_start, tail) };
    }

    debug_assert_eq!(base, aligned);
    debug_assert!(base.is_multiple_of(HUGE_PAGE_SIZE));
    Ok(base)
}

impl LinuxHost {
    /// Allocate a private anonymous region intended for dense memory workloads.
    ///
    /// - When `len` (rounded up to `self.page_size`) is at least [`HUGE_PAGE_SIZE`],
    ///   the mapping base is guaranteed 2 MiB-aligned and advised with
    ///   `MADV_HUGEPAGE` (ignoring `EINVAL` / `EOPNOTSUPP` on kernels without THP).
    /// - When smaller than [`HUGE_PAGE_SIZE`], the mapping keeps `MADV_NOHUGEPAGE`
    ///   so small allocations never incur THP inflation.
    pub fn alloc_dense_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let aligned_len = len
            .checked_next_multiple_of(self.page_size)
            .ok_or(HostError::InvalidArgument)?;

        let (base, advice) = if aligned_len >= HUGE_PAGE_SIZE {
            let base = mmap_aligned_2m(
                aligned_len,
                (PROT_READ | PROT_WRITE) as usize,
                (MAP_PRIVATE | MAP_ANONYMOUS) as usize,
                -1,
                0,
            )
            .map_err(errno_to_host)?;
            (base, sys::MADV_HUGEPAGE)
        } else {
            // SAFETY: `addr == 0` requests a fresh private anonymous kernel mapping.
            let base = unsafe {
                sys::mmap(
                    0,
                    aligned_len,
                    (PROT_READ | PROT_WRITE) as usize,
                    (MAP_PRIVATE | MAP_ANONYMOUS) as usize,
                    -1,
                    0,
                )
            }
            .map_err(errno_to_host)?;
            (base, sys::MADV_NOHUGEPAGE)
        };

        // SAFETY: `[base, base + aligned_len)` was just mapped above.
        if let Err(errno) = unsafe { sys::madvise(base, aligned_len, advice) }
            && errno != Errno::EINVAL.raw()
            && errno != Errno::EOPNOTSUPP.raw()
        {
            // SAFETY: Unmap the region we just created before returning the error.
            let _ = unsafe { sys::munmap(base, aligned_len) };
            return Err(errno_to_host(errno));
        }

        let id = RegionId(BackingRegistry::next_id());
        self.regions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id,
                OwnedRegion {
                    base,
                    len: aligned_len,
                    kind: RegionKind::PrivateAnon,
                    fd_offset: 0,
                    source_id: None,
                    fd: None,
                    seek_lock: Mutex::new(()),
                },
            );

        Ok(HostRegion {
            id,
            base,
            len: aligned_len,
        })
    }

    /// Allocate a shareable `memfd`-backed region intended for dense memory workloads.
    ///
    /// When `len` (rounded up to `self.page_size`) is at least [`HUGE_PAGE_SIZE`],
    /// the warden's `MAP_SHARED` mapping is placed at a 2 MiB-aligned virtual
    /// address and advised with `MADV_HUGEPAGE` (ignoring `EINVAL` / `EOPNOTSUPP`).
    /// The backing is registered in [`BackingRegistry`] identically to
    /// [`rvisor_kernel_core::Host::alloc_backing`].
    pub fn alloc_dense_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let aligned_len = len
            .checked_next_multiple_of(self.page_size)
            .ok_or(HostError::InvalidArgument)?;
        let len_i64 = i64::try_from(aligned_len).map_err(|_| HostError::InvalidArgument)?;

        let raw_fd = sys::memfd_create(b"rvisor-dense-backing\0", sys::MFD_CLOEXEC)
            .map_err(errno_to_host)?;
        let owned_fd = Arc::new(OwnedFd::new(raw_fd));

        sys::ftruncate(raw_fd, len_i64).map_err(errno_to_host)?;

        let base = if aligned_len >= HUGE_PAGE_SIZE {
            let base = mmap_aligned_2m(
                aligned_len,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                raw_fd,
                0,
            )
            .map_err(errno_to_host)?;

            // SAFETY: `[base, base + aligned_len)` was just mapped above.
            if let Err(errno) = unsafe { sys::madvise(base, aligned_len, sys::MADV_HUGEPAGE) }
                && errno != Errno::EINVAL.raw()
                && errno != Errno::EOPNOTSUPP.raw()
            {
                // SAFETY: Unmap the region we just created before returning the error.
                let _ = unsafe { sys::munmap(base, aligned_len) };
                return Err(errno_to_host(errno));
            }
            base
        } else {
            // SAFETY: `addr == 0` requests a fresh kernel-chosen mapping.
            unsafe {
                sys::mmap(
                    0,
                    aligned_len,
                    (PROT_READ | PROT_WRITE) as usize,
                    MAP_SHARED as usize,
                    raw_fd,
                    0,
                )
            }
            .map_err(errno_to_host)?
        };

        let id = RegionId(BackingRegistry::next_id());
        let mut regions = self.regions.write().unwrap_or_else(|e| e.into_inner());
        self.registry.register_owned(
            id,
            BackingEntry {
                fd: raw_fd,
                fd_offset: 0,
                base,
                len: aligned_len,
                kind: RegionKind::SharedMemfd,
            },
            Some(Arc::clone(&owned_fd)),
        );
        regions.insert(
            id,
            OwnedRegion {
                base,
                len: aligned_len,
                kind: RegionKind::SharedMemfd,
                fd_offset: 0,
                source_id: None,
                fd: Some(owned_fd),
                seek_lock: Mutex::new(()),
            },
        );

        Ok(HostRegion {
            id,
            base,
            len: aligned_len,
        })
    }

    /// Advise the kernel to back `[offset, offset + len)` of `region` with 2 MiB
    /// transparent hugepages (`MADV_HUGEPAGE`).
    ///
    /// Returns [`HugepageAdvice::Unaligned`] if `len == 0` or if `base + offset`
    /// or `len` is not 2 MiB-aligned, and [`HugepageAdvice::Unsupported`] if the
    /// kernel rejects `MADV_HUGEPAGE` with `EINVAL` or `EOPNOTSUPP`.
    pub fn advise_hugepage(
        &self,
        region: RegionId,
        offset: usize,
        len: usize,
    ) -> Result<HugepageAdvice, HostError> {
        let regions = self.regions.read().unwrap_or_else(|e| e.into_inner());
        let owned = regions.get(&region).ok_or(HostError::NotFound)?;

        let end = offset.checked_add(len).ok_or(HostError::InvalidArgument)?;
        if end > owned.len {
            return Err(HostError::InvalidArgument);
        }

        let addr = owned
            .base
            .checked_add(offset)
            .ok_or(HostError::InvalidArgument)?;
        if len == 0 || !addr.is_multiple_of(HUGE_PAGE_SIZE) || !len.is_multiple_of(HUGE_PAGE_SIZE) {
            return Ok(HugepageAdvice::Unaligned);
        }

        // SAFETY: `[addr, addr + len)` lies wholly within `owned`, which stays
        // mapped while the `regions` read lock is held.
        match unsafe { sys::madvise(addr, len, sys::MADV_HUGEPAGE) } {
            Ok(()) => Ok(HugepageAdvice::Advised),
            Err(e) if e == Errno::EINVAL.raw() || e == Errno::EOPNOTSUPP.raw() => {
                Ok(HugepageAdvice::Unsupported)
            }
            Err(e) => Err(errno_to_host(e)),
        }
    }

    /// Synchronously collapse `[offset, offset + len)` of `region` into 2 MiB
    /// transparent hugepages via Linux 6.1+ `MADV_COLLAPSE`.
    ///
    /// Returns [`HugepageAdvice::Unaligned`] if `len == 0` or if `base + offset`
    /// or `len` is not 2 MiB-aligned, and [`HugepageAdvice::Unsupported`] if the
    /// kernel rejects `MADV_COLLAPSE` with `EINVAL`, `EOPNOTSUPP`, or `ENOSYS`.
    pub fn collapse_hugepages(
        &self,
        region: RegionId,
        offset: usize,
        len: usize,
    ) -> Result<HugepageAdvice, HostError> {
        let regions = self.regions.read().unwrap_or_else(|e| e.into_inner());
        let owned = regions.get(&region).ok_or(HostError::NotFound)?;

        let end = offset.checked_add(len).ok_or(HostError::InvalidArgument)?;
        if end > owned.len {
            return Err(HostError::InvalidArgument);
        }

        let addr = owned
            .base
            .checked_add(offset)
            .ok_or(HostError::InvalidArgument)?;
        if len == 0 || !addr.is_multiple_of(HUGE_PAGE_SIZE) || !len.is_multiple_of(HUGE_PAGE_SIZE) {
            return Ok(HugepageAdvice::Unaligned);
        }

        // SAFETY: `[addr, addr + len)` lies wholly within `owned`, which stays
        // mapped while the `regions` read lock is held.
        match unsafe { sys::madvise(addr, len, sys::MADV_COLLAPSE) } {
            Ok(()) => Ok(HugepageAdvice::Collapsed),
            Err(e)
                if e == Errno::EINVAL.raw()
                    || e == Errno::EOPNOTSUPP.raw()
                    || e == Errno::ENOSYS.raw() =>
            {
                Ok(HugepageAdvice::Unsupported)
            }
            Err(e) => Err(errno_to_host(e)),
        }
    }
}
