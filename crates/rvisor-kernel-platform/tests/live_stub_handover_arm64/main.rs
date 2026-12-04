//! Acceptance tests for Phase 2B Step 8: live stub descriptor handover on arm64
//! `SeccompTrapPlatform` (M8/U3, M10/D12a/D12b).
//!
//! Covers:
//! 1. In-process Blue -> Green live handover over `UnixStream::pair` (`SCM_RIGHTS`),
//!    preserving guest memory mappings (including `MapSource::Device` under
//!    `--features test-device`), `/proc/<stub_pid>/maps` inode/offset continuity,
//!    continuous syscall sequence with zero spurious exits, `USER_NOTIF` slow-path
//!    (`x0 = 0x0000_7EFD_FFFF_FDFC`) continuity on Green, and exact-ID
//!    `BackingRegistry` / `LinuxHost` region & device descriptor transfer.
//! 2. Pre-`Commit` rollback: fencing (`EBUSY`), dropping `StagedLiveSpace` without
//!    activating, `abort_space_handoff`, and resuming cleanly on Blue.
//! 3. Cross-process Blue exit survival, lifeline orphan kill on Blue `SIGKILL`, and
//!    `stub_abi_digest` mismatch rejection.
//! 4. Zero `/proc/self/fd` or stub/slot process leaks after handover + teardown.

#![cfg(all(target_os = "linux", target_arch = "aarch64"))]

mod cross_process;
mod helpers;
mod in_process;
