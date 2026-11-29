//! Platform backends (`ptrace`, `seccomp-trap`, future KVM) and Linux/portable
//! [`rvisor_kernel_core::Host`] implementations.

pub mod host;
pub mod ptrace;
pub mod systrap;

#[cfg(target_os = "linux")]
pub(crate) mod sys;

pub use host::{BackingEntry, BackingRegistry, ConsoleSink, PortableHost, RegionKind};
pub use systrap::SeccompTrapConfig;

#[cfg(target_os = "linux")]
pub use host::LinuxHost;

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub use ptrace::PtracePlatform;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use systrap::SeccompTrapPlatform;
