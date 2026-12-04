//! Selective 2 MiB transparent-hugepage alignment and opt-in `madvise` helpers for [`LinuxHost`].
//!
//! Sparse small regions stay on `MADV_NOHUGEPAGE` / 4 KiB granularity by default so idle
//! sandbox PSS and `dirty_pages` bitmaps never inflate 512x. Large (>= 2 MiB, 2 MiB-aligned)
//! regions reserve 2 MiB-aligned virtual addresses on 4 KiB-page hosts so callers that explicitly
//! opt a known-dense range into [`LinuxHost::advise_hugepage`] or [`LinuxHost::collapse_hugepage`]
//! satisfy Linux's `(va & (2 MiB - 1)) == (fd_offset & (2 MiB - 1))` PMD requirement.

#[cfg(test)]
#[path = "hugepage_test.rs"]
mod tests;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, PROT_NONE};
use rvisor_kernel_core::{HostError, RegionId};

use crate::sys;

use super::super::RegionKind;
use super::{GUEST_PAGE_SIZE, LinuxHost, errno_to_host};

/// Standard 2 MiB PMD hugepage size on 4 KiB-page Linux `aarch64` and `x86_64` hosts.
pub(super) const TWO_MIB: usize = 2 * 1024 * 1024;

/// Map `len` bytes with `(prot, flags, fd, fd_offset)`, aligning the virtual base address to
/// [`TWO_MIB`] when `host_page_size == 4096`, `len >= TWO_MIB`, `len` is a multiple of
/// [`TWO_MIB`], and `fd_offset` is a multiple of [`TWO_MIB`].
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
        && len >= TWO_MIB
        && len.is_multiple_of(TWO_MIB)
        && fd_offset.is_multiple_of(TWO_MIB as u64)
        && let Some(reserve_len) = len.checked_add(TWO_MIB)
        && let Ok(raw) = unsafe {
            sys::mmap(
                0,
                reserve_len,
                PROT_NONE as usize,
                (MAP_PRIVATE | MAP_ANONYMOUS) as usize,
                -1,
                0,
            )
        }
    {
        let aligned = raw.next_multiple_of(TWO_MIB);
        let mapped = unsafe {
            sys::mmap(
                aligned,
                len,
                prot,
                flags | MAP_FIXED as usize,
                fd,
                fd_offset,
            )
        };
        match mapped {
            Ok(base) => {
                if aligned > raw {
                    let _ = unsafe { sys::munmap(raw, aligned - raw) };
                }
                let raw_end = raw + reserve_len;
                let mapped_end = aligned + len;
                if raw_end > mapped_end {
                    let _ = unsafe { sys::munmap(mapped_end, raw_end - mapped_end) };
                }
                return Ok(base);
            }
            Err(_) => {
                let _ = unsafe { sys::munmap(raw, reserve_len) };
            }
        }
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
    let aligned_start = start.checked_next_multiple_of(TWO_MIB)?;
    let aligned_end = end & !(TWO_MIB - 1);
    if aligned_end <= aligned_start {
        return None;
    }
    if kind == RegionKind::SharedMemfd {
        let rel = u64::try_from(aligned_start - base).ok()?;
        let file_off = fd_offset.checked_add(rel)?;
        if !file_off.is_multiple_of(TWO_MIB as u64) {
            return None;
        }
    }
    Some((aligned_start, aligned_end - aligned_start))
}

impl LinuxHost {
    /// Opt a known-dense subrange of a `PrivateAnon` or `SharedMemfd` region into 2 MiB
    /// transparent hugepages (`MADV_HUGEPAGE`).
    ///
    /// - Rejects `RegionKind::PrivateFile` with [`HostError::Unsupported`] so copy-on-write
    ///   file mappings never lose 4 KiB dirty-page granularity.
    /// - Operates on the maximal 2 MiB-aligned interior subrange (and requires matching 2 MiB
    ///   file-offset alignment on `SharedMemfd`). Returns `Ok(false)` when no 2 MiB-aligned
    ///   subrange fits, on non-4 KiB host page sizes, or when the kernel returns `EINVAL` /
    ///   `EOPNOTSUPP`.
    /// - Note: on `SharedMemfd`, `MADV_HUGEPAGE` only allocates 2 MiB shmem folios when the
    ///   host sets `/sys/kernel/mm/transparent_hugepage/shmem_enabled` to `advise` (or
    ///   `within_size`/`always`); when `shmem_enabled=never`, use [`Self::collapse_hugepage`]
    ///   after populating the range if the slab will be mapped into multiple stubs.
    pub fn advise_hugepage(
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

    /// Synchronously collapse a populated, known-dense subrange of a `PrivateAnon` or
    /// `SharedMemfd` region into 2 MiB PMDs via Linux 6.1+ `madvise(MADV_COLLAPSE)`.
    ///
    /// - Rejects `RegionKind::PrivateFile` with [`HostError::Unsupported`].
    /// - On `SharedMemfd`, succeeds even when `transparent_hugepage/shmem_enabled=never`, and
    ///   subsequent 2 MiB-aligned `MAP_SHARED` mappings (e.g. guest stubs) inherit 2 MiB
    ///   `ShmemPmdMapped` faults automatically.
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
