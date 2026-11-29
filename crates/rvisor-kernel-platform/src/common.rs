//! Shared platform helpers (Rule H2 validation, protection conversion, backing
//! resolution, and Linux stub-process utilities) reused across `ptrace` and
//! `systrap` backends.

use rvisor_kernel_abi::mm::{PROT_EXEC, PROT_NONE, PROT_READ, PROT_WRITE};
use rvisor_kernel_arch::AddressSpaceLayout;
use rvisor_kernel_core::{GuestRange, PlatformError, Prot};

#[cfg(target_os = "linux")]
use std::sync::Arc;

#[cfg(target_os = "linux")]
use rvisor_kernel_abi::errno::Errno;
#[cfg(target_os = "linux")]
use rvisor_kernel_abi::mm::{MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
#[cfg(target_os = "linux")]
use rvisor_kernel_core::MapSource;

#[cfg(target_os = "linux")]
use crate::host::{BackingRegistry, OwnedFd, RegionKind};

/// Validate a guest virtual address range against Rule H2 [`AddressSpaceLayout`].
///
/// Permits:
/// - Any non-empty page-aligned range strictly within `layout.user_mappable`, or
/// - The exact signal-return trampoline page (`layout.sigreturn_trampoline_page`,
///   length `layout.page_size`) inside `layout.vdso_reserved`.
///
/// Rejects zero-length ranges with [`PlatformError::InvalidArgument`] and any
/// misaligned, overflowing, or reserved-overlapping range (including
/// `low_reserved`, `stub_reserved`, and non-trampoline portions of `vdso_reserved`)
/// with [`PlatformError::InvalidAddress`].
pub fn validate_guest_range(
    layout: &AddressSpaceLayout,
    at: GuestRange,
) -> Result<(), PlatformError> {
    if at.len == 0 {
        return Err(PlatformError::InvalidArgument);
    }
    if at.end().is_none() || !at.is_page_aligned(layout.page_size) {
        return Err(PlatformError::InvalidAddress);
    }
    let is_trampoline = at.start == layout.sigreturn_trampoline_page && at.len == layout.page_size;
    if layout.is_user_mappable(at.start, at.len) || is_trampoline {
        Ok(())
    } else {
        Err(PlatformError::InvalidAddress)
    }
}

/// Convert [`Prot`] to Linux `PROT_*` bitflags.
#[inline]
pub fn prot_to_linux(prot: Prot) -> usize {
    let mut flags = PROT_NONE;
    if prot.read() {
        flags |= PROT_READ;
    }
    if prot.write() {
        flags |= PROT_WRITE;
    }
    if prot.exec() {
        flags |= PROT_EXEC;
    }
    flags as usize
}

/// Resolved backing descriptor for a stub `mmap(2)` call.
///
/// Shared across Linux `ptrace` and `systrap` backends.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
pub(crate) struct ResolvedMapBacking {
    pub fd: i32,
    pub flags: usize,
    pub file_offset: u64,
    /// Keeps the underlying host file descriptor open for the duration of `mmap`.
    pub _fd_guard: Option<Arc<OwnedFd>>,
}

/// Resolve and validate a [`MapSource`] against [`BackingRegistry`] for stub `mmap(2)`.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
pub(crate) fn resolve_map_source(
    registry: &BackingRegistry,
    layout: &AddressSpaceLayout,
    at: GuestRange,
    src: MapSource,
) -> Result<ResolvedMapBacking, PlatformError> {
    let run = match src {
        MapSource::Extents(run) => run,
        MapSource::Device(_) => return Err(PlatformError::Unsupported),
    };

    if run.len != at.len || !run.offset.is_multiple_of(layout.page_size) {
        return Err(PlatformError::InvalidArgument);
    }

    let (entry, fd_guard) = registry
        .get_with_guard(run.backing)
        .ok_or(PlatformError::InvalidArgument)?;

    if entry.fd < 0 || entry.len == 0 {
        return Err(PlatformError::InvalidArgument);
    }

    let run_end = run
        .offset
        .checked_add(run.len)
        .ok_or(PlatformError::InvalidArgument)?;

    let (flags, max_len) = match entry.kind {
        RegionKind::SharedMemfd => ((MAP_SHARED | MAP_FIXED) as usize, entry.len as u64),
        RegionKind::PrivateFile => {
            // Read-only file sources are ALWAYS mapped `MAP_PRIVATE` so guest
            // writes can never propagate back to the source file.
            let padded = (entry.len as u64)
                .checked_next_multiple_of(layout.page_size)
                .ok_or(PlatformError::InvalidArgument)?;
            ((MAP_PRIVATE | MAP_FIXED) as usize, padded)
        }
        RegionKind::PrivateAnon => return Err(PlatformError::InvalidArgument),
    };

    if run_end > max_len {
        return Err(PlatformError::InvalidArgument);
    }

    let file_offset = entry
        .fd_offset
        .checked_add(run.offset)
        .ok_or(PlatformError::InvalidArgument)?;
    file_offset
        .checked_add(run.len)
        .and_then(|end| i64::try_from(end).ok())
        .ok_or(PlatformError::InvalidArgument)?;

    Ok(ResolvedMapBacking {
        fd: entry.fd,
        flags,
        file_offset,
        _fd_guard: fd_guard,
    })
}

/// Convert a positive Linux errno into [`PlatformError`].
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[inline]
pub(crate) fn errno_to_platform(errno: i32) -> PlatformError {
    if errno == Errno::ENOMEM.raw() {
        PlatformError::OutOfMemory
    } else {
        PlatformError::Backend(errno)
    }
}

/// Clean D-cache to PoU and invalidate I-cache for `[start, start + len)` on AArch64.
///
/// # Safety
/// `[start, start + len)` must be mapped readable in the current address space.
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub(crate) unsafe fn flush_icache_range_aarch64(start: usize, len: usize) {
    use core::arch::asm;

    let ctr: u64;
    unsafe {
        asm!("mrs {ctr}, ctr_el0", ctr = out(reg) ctr, options(nomem, nostack, preserves_flags));
    }
    let dline = 4usize << ((ctr >> 16) & 0xf);
    let iline = 4usize << (ctr & 0xf);
    let end = start + len;

    let mut addr = start & !(dline - 1);
    while addr < end {
        unsafe {
            asm!("dc cvau, {a}", a = in(reg) addr, options(nostack, preserves_flags));
        }
        addr += dline;
    }
    unsafe {
        asm!("dsb ish", options(nostack, preserves_flags));
    }

    let mut addr = start & !(iline - 1);
    while addr < end {
        unsafe {
            asm!("ic ivau, {a}", a = in(reg) addr, options(nostack, preserves_flags));
        }
        addr += iline;
    }
    unsafe {
        asm!("dsb ish", "isb", options(nostack, preserves_flags));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_kernel_arch::arm64::ARM64_LAYOUT;

    #[test]
    fn validate_guest_range_enforces_rule_h2() {
        // User-mappable ranges pass.
        assert_eq!(
            validate_guest_range(&ARM64_LAYOUT, GuestRange::new(0x1_0000, 0x1000)),
            Ok(())
        );
        // Trampoline page passes.
        assert_eq!(
            validate_guest_range(
                &ARM64_LAYOUT,
                GuestRange::new(
                    ARM64_LAYOUT.sigreturn_trampoline_page,
                    ARM64_LAYOUT.page_size
                )
            ),
            Ok(())
        );
        // Zero length -> InvalidArgument.
        assert_eq!(
            validate_guest_range(&ARM64_LAYOUT, GuestRange::new(0x1_0000, 0)),
            Err(PlatformError::InvalidArgument)
        );
        // Misaligned -> InvalidAddress.
        assert_eq!(
            validate_guest_range(&ARM64_LAYOUT, GuestRange::new(0x1_0004, 0x1000)),
            Err(PlatformError::InvalidAddress)
        );
        assert_eq!(
            validate_guest_range(&ARM64_LAYOUT, GuestRange::new(0x1_0000, 0x800)),
            Err(PlatformError::InvalidAddress)
        );
        // Low reserved -> InvalidAddress.
        assert_eq!(
            validate_guest_range(&ARM64_LAYOUT, GuestRange::new(0, 0x1000)),
            Err(PlatformError::InvalidAddress)
        );
        assert_eq!(
            validate_guest_range(&ARM64_LAYOUT, GuestRange::new(0xF000, 0x2000)),
            Err(PlatformError::InvalidAddress)
        );
        // Non-trampoline vdso_reserved -> InvalidAddress.
        assert_eq!(
            validate_guest_range(
                &ARM64_LAYOUT,
                GuestRange::new(
                    ARM64_LAYOUT.sigreturn_trampoline_page + ARM64_LAYOUT.page_size,
                    ARM64_LAYOUT.page_size
                )
            ),
            Err(PlatformError::InvalidAddress)
        );
        // Spanning past trampoline page -> InvalidAddress.
        assert_eq!(
            validate_guest_range(
                &ARM64_LAYOUT,
                GuestRange::new(
                    ARM64_LAYOUT.sigreturn_trampoline_page,
                    ARM64_LAYOUT.page_size * 2
                )
            ),
            Err(PlatformError::InvalidAddress)
        );
        // Stub reserved -> InvalidAddress.
        assert_eq!(
            validate_guest_range(
                &ARM64_LAYOUT,
                GuestRange::new(ARM64_LAYOUT.stub_reserved.start, 0x1000)
            ),
            Err(PlatformError::InvalidAddress)
        );
        // Overflow -> InvalidAddress.
        assert_eq!(
            validate_guest_range(&ARM64_LAYOUT, GuestRange::new(u64::MAX - 0xFFF, 0x2000)),
            Err(PlatformError::InvalidAddress)
        );
    }
}
