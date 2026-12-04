//! Integration tests for Linux x86-64 KVM `Machine` / `MachineArch` and
//! `GuestRam`.
//!
//! On hosts without `/dev/kvm`, `Kvm::open` returns
//! `Err(PlatformError::Unsupported)` and each KVM test skips cleanly.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

mod boot;
mod devices_and_cpuid;
mod dirty;
mod dirty_concurrent;
mod harness;
mod missing;
mod state;
mod state_msrs_and_smp;
