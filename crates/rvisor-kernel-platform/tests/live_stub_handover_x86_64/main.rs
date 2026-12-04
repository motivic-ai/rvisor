//! Acceptance tests for live stub descriptor handover on x86-64
//! `SeccompTrapPlatform` (Issue #953).
//!
//! Covers:
//! 1. In-process Blue -> Green live handover over `UnixStream::pair` (`SCM_RIGHTS`),
//!    preserving guest memory mappings (including `MapSource::Device` under
//!    `--features test-device`), `/proc/<stub_pid>/maps` inode/offset continuity,
//!    continuous syscall sequence, XMM/FP state continuity, and exact-ID
//!    `BackingRegistry` / `LinuxHost` region & device descriptor transfer.
//! 2. Multi-vCPU concurrent live handover preserving multiple vCPU slots.
//! 3. Pre-`Commit` rollback: fencing (`EBUSY`), dropping `StagedLiveSpace` without
//!    activating, `abort_space_handoff`, resuming cleanly on Blue, then committing to Green.
//! 4. `Usertrap` syscall-site patching (`patch_threshold = 1`) across abort & commit:
//!    patch on Blue -> export (unpatches) -> abort -> re-patch on Blue -> export ->
//!    commit -> re-patch and execute patched syscalls on Green.
//! 5. Cross-process Blue exit survival, lifeline orphan auto-exit on Blue `SIGKILL`
//!    and post-commit `StagedLiveSpace` drop, plus validation/security rejections
//!    (digest/arch/version/magic/fd-count mismatch, `handover_lifeline_ns == 0`,
//!    duplicate export, active-vCPU export).
//! 6. Zero `/proc/self/fd` or stub process leaks after handover + teardown.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

mod cross_process;
mod helpers;
mod in_process;
