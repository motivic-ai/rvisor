//! `MapSource::Device`: a registered host descriptor is mapped into a live
//! guest address space at an exact file offset, on `PtracePlatform` and
//! `SeccompTrapPlatform`.
//!
//! A `memfd` stands in for the device node. Run with
//! `cargo xtask test rvisor-kernel-platform device_mmio`.

#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

mod helpers;
mod memfd;
#[cfg(target_arch = "x86_64")]
mod nvidia;
