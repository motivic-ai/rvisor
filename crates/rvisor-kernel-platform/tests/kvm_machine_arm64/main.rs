//! Integration tests for Linux arm64 KVM [`Machine`] / [`MachineArch`].
//!
//! On hosts without `/dev/kvm` or arm64 KVM GICv3/PSCI support, each KVM test
//! skips cleanly with a printed reason.

#![cfg(all(target_os = "linux", target_arch = "aarch64"))]

mod asm_guests;
mod dirty_advanced;
mod dirty_basic;
mod dirty_huge_and_missing;
mod helpers;
mod lifecycle_and_io;
mod nisv;
mod rollback;
mod save_restore;
