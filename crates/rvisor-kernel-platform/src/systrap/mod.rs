//! Shared `seccomp-trap` (`systrap`) platform configuration and architecture
//! backend exports.
//!
//! Guest address spaces run inside isolated stub processes pinned strictly
//! inside the architecture's Rule H2 `stub_reserved` window, communicating with
//! the warden over shared memory (spin-before-futex fast path) with zero
//! `ptrace` involvement on the hot path.
//!
//! Architecture-specific implementations live beside one another (`x86_64.rs`
//! and `arm64.rs`) while sharing [`SeccompTrapConfig`].

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub mod arm64;

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub use arm64::SeccompTrapPlatform;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod x86_64;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use x86_64::SeccompTrapPlatform;

/// Configuration knobs for `SeccompTrapPlatform`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SeccompTrapConfig {
    /// Duration (in nanoseconds) that the warden and stub busy-spin on
    /// shared-memory handoff atomics before falling back to cross-process
    /// `FUTEX_WAIT` / `FUTEX_WAKE`.
    ///
    /// Setting `spin_ns = 0` disables busy-spinning completely (pure futex mode).
    pub spin_ns: u64,
}

impl SeccompTrapConfig {
    /// Default spin window before futex fallback (empirically tuned via
    /// head-to-head benchmarks).
    pub const DEFAULT_SPIN_NS: u64 = 50_000;

    /// Pure-futex configuration (`spin_ns = 0`, zero busy-spinning).
    #[inline]
    pub const fn pure_futex() -> Self {
        Self { spin_ns: 0 }
    }

    /// Spin-then-futex configuration with an explicit spin window in nanoseconds.
    #[inline]
    pub const fn with_spin_ns(spin_ns: u64) -> Self {
        Self { spin_ns }
    }
}

impl Default for SeccompTrapConfig {
    fn default() -> Self {
        Self {
            spin_ns: Self::DEFAULT_SPIN_NS,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_constructors_and_default() {
        let def = SeccompTrapConfig::default();
        assert_eq!(def.spin_ns, SeccompTrapConfig::DEFAULT_SPIN_NS);
        assert_eq!(SeccompTrapConfig::pure_futex().spin_ns, 0);
        assert_eq!(SeccompTrapConfig::with_spin_ns(10_000).spin_ns, 10_000);
    }
}
