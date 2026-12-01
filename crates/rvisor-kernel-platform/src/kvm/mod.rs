//! KVM execution platform backends (`K1`: warden on host).
//!
//! Architecture-specific KVM implementations live in sibling modules
//! (`x86_64.rs`, and later `arm64.rs`) so each architecture slots cleanly
//! behind [`rvisor_kernel_core::Platform`].

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod dirty_ring;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod sys;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod vm;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod x86_64;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use x86_64::{KvmDirtyMode, KvmPageTableStats, KvmPlatform};
