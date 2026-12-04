//! Selective 2 MiB transparent-hugepage alignment, opt-in `madvise` (`MADV_HUGEPAGE` /
//! `MADV_COLLAPSE`), and dense slab allocation helpers for [`LinuxHost`].
//!
//! Default [`rvisor_kernel_core::Host`] allocation paths keep `MADV_NOHUGEPAGE` / 4 KiB
//! granularity so sparse sandboxes incur zero RSS or `dirty_pages` inflation. Large
//! (`>= 2 MiB`, 2 MiB-aligned) regions reserve 2 MiB-aligned virtual addresses on 4 KiB-page
//! hosts so callers that explicitly opt a known-dense range into [`LinuxHost::advise_hugepage`],
//! [`LinuxHost::advise_hugepage_subrange`], [`LinuxHost::collapse_hugepages`], or
//! [`LinuxHost::collapse_hugepage`] satisfy Linux's `(va & (2 MiB - 1)) == (fd_offset & (2 MiB - 1))`
//! PMD requirement.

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
use super::{GUEST_PAGE_SIZE, LinuxHost, OwnedRegion, errno_to_host};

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

/// Map `len` bytes with `(prot, flags, fd, fd_offset)`, aligning the virtual base address to
/// [`HUGE_PAGE_SIZE`] when `host_page_size == 4096`, `len >= HUGE_PAGE_SIZE`, `len` is a
/// multiple of [`HUGE_PAGE_SIZE`], and `fd_offset` is a multiple of [`HUGE_PAGE_SIZE`].
///
/// Falls back to a plain kernel-chosen `mmap(0, ...)` if the temporary `len + 2 MiB` virtual
/// reservation fails (e.g. under tight `RLIMIT_AS`), so callers never fail when plain `mmap`
/// would succeed.
///
/// # Safety
///
/// Caller must supply a valid `(prot, flags, fd, fd_offset)` combination for `sys::mmap`.
pub(super) unsafe fn mmap_maybe_aligned_2m(
    len: usize,
    prot: usize,
    flags: usize,
    fd: i32,
    fd_offset: u64,
    host_page_size: usize,
) -> Result<usize, i32> {
    if host_page_size == GUEST_PAGE_SIZE
        && len >= HUGE_PAGE_SIZE
        && len.is_multiple_of(HUGE_PAGE_SIZE)
        && fd_offset.is_multiple_of(HUGE_PAGE_SIZE as u64)
        && let Ok(base) = mmap_aligned_2m(len, prot, flags, fd, fd_offset)
    {
        return Ok(base);
    }

    // SAFETY: Caller guarantees `(prot, flags, fd, fd_offset)` are valid for `sys::mmap`.
    unsafe { sys::mmap(0, len, prot, flags, fd, fd_offset) }
}

/// Compute the maximal 2 MiB-aligned interior subrange `(addr, len)` within `[base + byte_offset,
/// base + byte_offset + len)` whose file offset (for `SharedMemfd`) is also 2 MiB-aligned.
pub(super) fn aligned_2m_subrange(
    base: usize,
    byte_offset: usize,
    len: usize,
    fd_offset: u64,
    kind: RegionKind,
) -> Option<(usize, usize)> {
    let start = base.checked_add(byte_offset)?;
    let end = start.checked_add(len)?;
    let aligned_start = start.checked_next_multiple_of(HUGE_PAGE_SIZE)?;
    let aligned_end = end & !(HUGE_PAGE_SIZE - 1);
    if aligned_end <= aligned_start {
        return None;
    }
    if kind == RegionKind::SharedMemfd {
        let rel = u64::try_from(aligned_start - base).ok()?;
        let file_off = fd_offset.checked_add(rel)?;
        if !file_off.is_multiple_of(HUGE_PAGE_SIZE as u64) {
            return None;
        }
    }
    Some((aligned_start, aligned_end - aligned_start))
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
    /// Rejects `RegionKind::PrivateFile` with [`HostError::Unsupported`], returns
    /// [`HugepageAdvice::Unaligned`] if `len == 0` or if `base + offset` or `len`
    /// is not 2 MiB-aligned (or `SharedMemfd` file offset is not 2 MiB-aligned),
    /// and returns [`HugepageAdvice::Unsupported`] if the kernel rejects
    /// `MADV_HUGEPAGE` with `EINVAL` or `EOPNOTSUPP`.
    pub fn advise_hugepage(
        &self,
        region: RegionId,
        offset: usize,
        len: usize,
    ) -> Result<HugepageAdvice, HostError> {
        let regions = self.regions.read().unwrap_or_else(|e| e.into_inner());
        let owned = regions.get(&region).ok_or(HostError::NotFound)?;

        if owned.kind == RegionKind::PrivateFile {
            return Err(HostError::Unsupported);
        }
        let end = offset.checked_add(len).ok_or(HostError::InvalidArgument)?;
        if end > owned.len {
            return Err(HostError::InvalidArgument);
        }

        let addr = owned
            .base
            .checked_add(offset)
            .ok_or(HostError::InvalidArgument)?;
        if len == 0
            || !addr.is_multiple_of(HUGE_PAGE_SIZE)
            || !len.is_multiple_of(HUGE_PAGE_SIZE)
            || (owned.kind == RegionKind::SharedMemfd
                && !(owned.fd_offset.wrapping_add(offset as u64))
                    .is_multiple_of(HUGE_PAGE_SIZE as u64))
        {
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
    /// Rejects `RegionKind::PrivateFile` with [`HostError::Unsupported`], returns
    /// [`HugepageAdvice::Unaligned`] if `len == 0` or if `base + offset` or `len`
    /// is not 2 MiB-aligned, and returns [`HugepageAdvice::Unsupported`] if the
    /// kernel rejects `MADV_COLLAPSE` with `EINVAL`, `EOPNOTSUPP`, or `ENOSYS`.
    pub fn collapse_hugepages(
        &self,
        region: RegionId,
        offset: usize,
        len: usize,
    ) -> Result<HugepageAdvice, HostError> {
        let regions = self.regions.read().unwrap_or_else(|e| e.into_inner());
        let owned = regions.get(&region).ok_or(HostError::NotFound)?;

        if owned.kind == RegionKind::PrivateFile {
            return Err(HostError::Unsupported);
        }
        let end = offset.checked_add(len).ok_or(HostError::InvalidArgument)?;
        if end > owned.len {
            return Err(HostError::InvalidArgument);
        }

        let addr = owned
            .base
            .checked_add(offset)
            .ok_or(HostError::InvalidArgument)?;
        if len == 0
            || !addr.is_multiple_of(HUGE_PAGE_SIZE)
            || !len.is_multiple_of(HUGE_PAGE_SIZE)
            || (owned.kind == RegionKind::SharedMemfd
                && !(owned.fd_offset.wrapping_add(offset as u64))
                    .is_multiple_of(HUGE_PAGE_SIZE as u64))
        {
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

    /// Opt the maximal 2 MiB-aligned interior subrange of `[byte_offset, byte_offset + len)`
    /// inside a `PrivateAnon` or `SharedMemfd` region into 2 MiB transparent hugepages
    /// (`MADV_HUGEPAGE`).
    ///
    /// - Rejects `RegionKind::PrivateFile` with [`HostError::Unsupported`] so copy-on-write
    ///   file mappings never lose 4 KiB dirty-page granularity.
    /// - Returns `Ok(false)` when no 2 MiB-aligned subrange fits, on non-4 KiB host page sizes,
    ///   or when the kernel returns `EINVAL` / `EOPNOTSUPP`.
    pub fn advise_hugepage_subrange(
        &self,
        region: RegionId,
        byte_offset: usize,
        len: usize,
    ) -> Result<bool, HostError> {
        let regions = self.regions.read().unwrap_or_else(|e| e.into_inner());
        let owned = regions.get(&region).ok_or(HostError::NotFound)?;

        validate_hugepage_args(owned.len, owned.kind, byte_offset, len)?;
        if len == 0 || self.page_size != GUEST_PAGE_SIZE {
            return Ok(false);
        }
        let Some((addr, aligned_len)) =
            aligned_2m_subrange(owned.base, byte_offset, len, owned.fd_offset, owned.kind)
        else {
            return Ok(false);
        };

        // SAFETY: `[addr, addr + aligned_len)` lies strictly within the live mapping locked
        // by `regions`.
        match unsafe { sys::madvise(addr, aligned_len, sys::MADV_HUGEPAGE) } {
            Ok(()) => Ok(true),
            Err(e) if e == Errno::EINVAL.raw() || e == Errno::EOPNOTSUPP.raw() => Ok(false),
            Err(e) => Err(errno_to_host(e)),
        }
    }

    /// Synchronously collapse the maximal 2 MiB-aligned interior subrange of a populated,
    /// known-dense `PrivateAnon` or `SharedMemfd` region into 2 MiB PMDs via Linux 6.1+
    /// `madvise(MADV_COLLAPSE)`.
    ///
    /// - Rejects `RegionKind::PrivateFile` with [`HostError::Unsupported`].
    /// - On `PrivateAnon`, temporarily clears `VM_NOHUGEPAGE` (`MADV_HUGEPAGE`) on the aligned
    ///   subrange because Linux rejects `MADV_COLLAPSE` with `EINVAL` on `VM_NOHUGEPAGE` VMAs,
    ///   and restores `MADV_NOHUGEPAGE` if `MADV_COLLAPSE` is unsupported or fails.
    /// - Returns `Ok(true)` when collapsed, `Ok(false)` when no 2 MiB subrange fits, host
    ///   pages are not 4 KiB, or the kernel declines (`EINVAL`, `EOPNOTSUPP`, `EPERM`,
    ///   `ENOMEM`, `EAGAIN`, `EBUSY`).
    pub fn collapse_hugepage(
        &self,
        region: RegionId,
        byte_offset: usize,
        len: usize,
    ) -> Result<bool, HostError> {
        let regions = self.regions.read().unwrap_or_else(|e| e.into_inner());
        let owned = regions.get(&region).ok_or(HostError::NotFound)?;

        validate_hugepage_args(owned.len, owned.kind, byte_offset, len)?;
        if len == 0 || self.page_size != GUEST_PAGE_SIZE {
            return Ok(false);
        }
        let Some((addr, aligned_len)) =
            aligned_2m_subrange(owned.base, byte_offset, len, owned.fd_offset, owned.kind)
        else {
            return Ok(false);
        };

        let cleared_nohuge = if owned.kind == RegionKind::PrivateAnon {
            // SAFETY: `[addr, addr + aligned_len)` lies strictly within the live mapping locked
            // by `regions`.
            match unsafe { sys::madvise(addr, aligned_len, sys::MADV_HUGEPAGE) } {
                Ok(()) => true,
                Err(e) if e == Errno::EINVAL.raw() || e == Errno::EOPNOTSUPP.raw() => {
                    return Ok(false);
                }
                Err(e) => return Err(errno_to_host(e)),
            }
        } else {
            false
        };

        // SAFETY: `[addr, addr + aligned_len)` lies strictly within the live mapping locked
        // by `regions`.
        match unsafe { sys::madvise(addr, aligned_len, sys::MADV_COLLAPSE) } {
            Ok(()) => Ok(true),
            Err(e)
                if e == Errno::EINVAL.raw()
                    || e == Errno::EOPNOTSUPP.raw()
                    || e == Errno::EPERM.raw()
                    || e == Errno::ENOMEM.raw()
                    || e == Errno::EAGAIN.raw()
                    || e == Errno::EBUSY.raw() =>
            {
                if cleared_nohuge {
                    let _ = unsafe { sys::madvise(addr, aligned_len, sys::MADV_NOHUGEPAGE) };
                }
                Ok(false)
            }
            Err(e) => {
                if cleared_nohuge {
                    let _ = unsafe { sys::madvise(addr, aligned_len, sys::MADV_NOHUGEPAGE) };
                }
                Err(errno_to_host(e))
            }
        }
    }
}

fn validate_hugepage_args(
    region_len: usize,
    kind: RegionKind,
    byte_offset: usize,
    len: usize,
) -> Result<(), HostError> {
    if kind == RegionKind::PrivateFile {
        return Err(HostError::Unsupported);
    }
    if !byte_offset.is_multiple_of(GUEST_PAGE_SIZE) || !len.is_multiple_of(GUEST_PAGE_SIZE) {
        return Err(HostError::InvalidArgument);
    }
    let end = byte_offset
        .checked_add(len)
        .ok_or(HostError::InvalidArgument)?;
    if end > region_len {
        return Err(HostError::InvalidArgument);
    }
    Ok(())
}
