//! Shared `ptrace` platform helpers and architecture-specific backend exports.
//!
//! Architecture-specific implementations live beside one another (`arm64.rs`
//! today, `x86_64.rs` alongside it for x86-64).

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub mod arm64;

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub use arm64::{PtraceAddressSpace, PtracePlatform, PtraceVcpu};

pub use crate::common::{prot_to_linux, validate_guest_range};

#[cfg(target_os = "linux")]
#[allow(unused_imports)]
pub(crate) use crate::common::{ResolvedMapBacking, resolve_map_source};
