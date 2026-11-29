//! Platform backends (`ptrace`, future KVM / `seccomp-trap`) and Linux/portable
//! [`rvisor_kernel_core::Host`] implementations.

pub mod host;
pub mod ptrace;

#[cfg(target_os = "linux")]
pub(crate) mod sys;

pub use host::{BackingEntry, BackingRegistry, ConsoleSink, PortableHost, RegionKind};

#[cfg(target_os = "linux")]
pub use host::LinuxHost;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
pub use ptrace::PtracePlatform;
