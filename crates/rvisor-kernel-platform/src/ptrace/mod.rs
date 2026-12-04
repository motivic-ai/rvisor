//! Shared `ptrace` platform helpers and architecture-specific backend exports.
//!
//! Architecture-specific implementations live beside one another (`arm64.rs`
//! and `x86_64.rs`).
//!
//! ## Stub pool support (x86-64 vs arm64)
//!
//! - On x86-64, `PtracePlatform` keeps a small pool of pre-booted stub processes
//!   (`DEFAULT_STUB_POOL_SIZE = 1`, capped at `MAX_STUB_POOL_SIZE = 8`, overridable
//!   via `RVISOR_PTRACE_STUB_POOL=N`) because the stub thread-group leader runs an
//!   untraced socketpair RPC loop that can be handed off to any `new_address_space`
//!   caller (`BENCHMARKS.md`, #1483).
//! - On arm64, `PtracePlatform` does not implement a stub pool and does not read
//!   `RVISOR_PTRACE_STUB_POOL`, because each address space spawns a dedicated
//!   control OS thread (`CtrlHandle`) that owns its traced stub thread-group leader
//!   directly via `PTRACE_ATTACH` + `PTRACE_O_EXITKILL` (Linux `ptrace` binds a
//!   tracee strictly to the tracer OS thread that attached to it).

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub mod arm64;

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub use arm64::PtracePlatform;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod x86_64;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use x86_64::PtracePlatform;

use rvisor_kernel_abi::mm::{PROT_EXEC, PROT_NONE, PROT_READ, PROT_WRITE};
use rvisor_kernel_arch::AddressSpaceLayout;
use rvisor_kernel_core::{GuestRange, PlatformError, Prot};

#[cfg(target_os = "linux")]
use std::sync::Arc;

#[cfg(target_os = "linux")]
use rvisor_kernel_abi::mm::{MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
#[cfg(target_os = "linux")]
use rvisor_kernel_core::{DeviceRange, MapSource};

#[cfg(target_os = "linux")]
use crate::host::{BackingRegistry, OwnedFd, RegionKind};

/// Validate a guest virtual address range against Rule H2 [`AddressSpaceLayout`].
///
/// Permits:
/// - Any non-empty page-aligned range strictly within `layout.user_mappable`,
/// - The exact signal-return trampoline page (`layout.sigreturn_trampoline_page`,
///   length `layout.page_size`) inside `layout.vdso_reserved` (Page 0),
/// - The exact `vvar` data page (Page 2 of `layout.vdso_reserved`, separated from
///   the trampoline by an unmapped guard page at Page 1), or
/// - The exact `vdso` ELF code page (Page 3 of `layout.vdso_reserved`, immediately
///   following `vvar` so position-independent `vvar = vdso - page_size` holds).
///
/// Rejects zero-length ranges with [`PlatformError::InvalidArgument`] and any
/// misaligned, overflowing, multi-page reserved, or unallocated reserved range
/// (including `low_reserved`, `stub_reserved`, the Page 1 guard page, and the
/// remaining unallocated tail of `vdso_reserved`) with
/// [`PlatformError::InvalidAddress`].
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
    let is_vvar = crate::vdso::vvar_page_for_layout(layout)
        .is_some_and(|addr| at.start == addr && at.len == layout.page_size);
    let is_vdso = crate::vdso::vdso_page_for_layout(layout)
        .is_some_and(|addr| at.start == addr && at.len == layout.page_size);
    if layout.is_user_mappable(at.start, at.len) || is_trampoline || is_vvar || is_vdso {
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

/// Resolved backing descriptor for an injected stub `mmap(2)` call.
///
/// Shared across Linux `ptrace` architectures (`arm64` today, `x86_64` alongside it).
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
        .get_with_guard(run.region)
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

/// Resolve a [`DeviceRange`] to its registered host descriptor for stub `mmap(2)`.
///
/// The mapping is `MAP_SHARED` at exactly `dev.offset`, so a caller that needs
/// offset == address (`/dev/nvidia-uvm`) passes `dev.offset == at.start`. Only
/// `layout.user_mappable` is accepted, never the reserved vDSO pages.
/// `dev.cache_mode` is not applied here: the host driver's own `mmap` handler
/// picks the caching attribute of a descriptor mapping.
///
/// What a caller has to know:
/// - `dev.len` is not checked against the device (a character device has no
///   size). Where the driver backs nothing, the host raises `SIGBUS`. Both
///   x86-64 and arm64 (`ptrace` and systrap) return every host `SIGBUS` from
///   `Platform::run` as `Exit::Signal` with `SIGBUS`, `BUS_ADRERR` and the
///   address: it is a bus error for the guest, not an extent fault to fix up
///   and retry.
/// - A `map` that fails before the driver is asked (a bad id, `EACCES`) leaves
///   what was at `at` in place. One that fails inside the driver's own `mmap`
///   handler may already have replaced it.
/// - The driver decides whether a descriptor can be mapped from the stub at
///   all. On NVIDIA 580.95.05 a descriptor that another process issued
///   `NV_ESC_RM_MAP_MEMORY` on can; `/dev/nvidia-uvm` only if `UVM_INITIALIZE`
///   carried `UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE`, else `EOPNOTSUPP`
///   (`crates/rvisor-warden-gpu/BENCHMARKS.md`, "Native NVIDIA confirmation
///   probe: first run"), and then only once per range at a time.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
pub(crate) fn resolve_device_range(
    registry: &BackingRegistry,
    layout: &AddressSpaceLayout,
    at: GuestRange,
    dev: DeviceRange,
) -> Result<ResolvedMapBacking, PlatformError> {
    if !layout.is_user_mappable(at.start, at.len) {
        return Err(PlatformError::InvalidAddress);
    }
    if dev.len != at.len || !dev.offset.is_multiple_of(layout.page_size) {
        return Err(PlatformError::InvalidArgument);
    }
    dev.offset
        .checked_add(dev.len)
        .and_then(|end| i64::try_from(end).ok())
        .ok_or(PlatformError::InvalidArgument)?;
    let fd = registry
        .device(dev.device_id)
        .ok_or(PlatformError::InvalidArgument)?;

    Ok(ResolvedMapBacking {
        fd: fd.as_raw_fd(),
        flags: (MAP_SHARED | MAP_FIXED) as usize,
        file_offset: dev.offset,
        _fd_guard: Some(fd),
    })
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
        // Page 1 guard page inside vdso_reserved -> InvalidAddress.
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
