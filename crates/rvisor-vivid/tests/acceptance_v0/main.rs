//! Acceptance tests for package V0: the first Vivid machine.
//!
//! Library acceptance tests: each name is a required behaviour, the body is yours to write against
//! the API you design. Tests that need `/dev/kvm` or the guest fixture skip with a printed reason
//! when it is absent. See `AGENTS.md` in this crate.

#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

mod helpers;
mod virtio_bounds;
mod virtio_devices;
mod virtio_transport;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod disks_and_pmem;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux_boot;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod mapped_lazy;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod mapped_restore;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod mapped_snapshot;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod pause_and_console;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod serial_restore;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod snapshot_controls;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod snapshot_linux;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod snapshot_round_trip;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod tiny_guest;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod x86_helpers;
