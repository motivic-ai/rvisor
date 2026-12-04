//! Comprehensive acceptance, security, concurrency, and regression tests for
//! the hardened Linux arm64 (`aarch64`) `SeccompTrapPlatform` (`SECCOMP_RET_TRAP`
//! + `SECCOMP_RET_USER_NOTIF` `-514`/`-516` slow path) backend.
//!
//! Strict peer of `tests/acceptance_systrap_x86_64.rs` plus arm64-specific
//! invariants (arbitrary 64-bit `x0` with low 32 bits `-514`/`-516`, TBI0
//! tagged-PC trap enforcement, `ESR_MAGIC` fault classification, `PSTATE`
//! validation, and live K5 arm64 vDSO execution).

#![cfg(all(target_os = "linux", target_arch = "aarch64"))]

mod cache_maint_reset_and_chunks;
mod core_execution;
mod fd_cache_and_slot0;
mod helpers;
mod hostile_guest;
mod kick_and_security;
mod lifecycle_and_smp;
