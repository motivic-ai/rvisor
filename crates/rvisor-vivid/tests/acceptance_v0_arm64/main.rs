//! Acceptance and integration tests for the arm64 Vivid machine.
//!
//! Compiled only on `aarch64-unknown-linux-*` so non-arm64 builds see an empty test binary.
//! Tests requiring `/dev/kvm` with arm64 GICv3/PSCI support or the arm64 Linux fixture skip
//! cleanly with a printed reason when unavailable.

#![cfg(all(target_os = "linux", target_arch = "aarch64"))]
#![forbid(unsafe_code)]

mod agent_channel;
mod asm;
mod device_snapshot;
mod disks_and_pmem;
mod helpers;
mod linux_boot;
mod mapped_restore;
mod partial_restore;
mod snapshot_controls;
mod snapshot_linux;
mod snapshot_round_trip;
mod tiny_guest;
