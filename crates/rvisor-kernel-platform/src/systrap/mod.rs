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
    /// x86-64 syscall-site patching: a `mov $nr, %eax; syscall` site that traps this many
    /// times is rewritten into a jump to stub code that skips `SIGSYS` + `rt_sigreturn`.
    /// `0` disables patching (also when the host lacks `FSGSBASE`). arm64 ignores it.
    pub patch_threshold: u32,
}

impl SeccompTrapConfig {
    /// Default spin window before futex fallback (empirically tuned via
    /// head-to-head benchmarks).
    pub const DEFAULT_SPIN_NS: u64 = 50_000;

    /// Default number of traps before a syscall site is patched.
    pub const DEFAULT_PATCH_THRESHOLD: u32 = 16;

    /// Pure-futex configuration (`spin_ns = 0`, zero busy-spinning).
    #[inline]
    pub const fn pure_futex() -> Self {
        Self::with_spin_ns(0)
    }

    /// Spin-then-futex configuration with an explicit spin window in nanoseconds.
    #[inline]
    pub const fn with_spin_ns(spin_ns: u64) -> Self {
        Self {
            spin_ns,
            patch_threshold: Self::DEFAULT_PATCH_THRESHOLD,
        }
    }

    /// The same configuration with syscall-site patching after `threshold` traps
    /// (`0` = off).
    #[inline]
    pub const fn with_patch_threshold(self, threshold: u32) -> Self {
        Self {
            patch_threshold: threshold,
            ..self
        }
    }
}

impl Default for SeccompTrapConfig {
    /// Spin window [`Self::DEFAULT_SPIN_NS`] and patching after
    /// [`Self::DEFAULT_PATCH_THRESHOLD`] traps; `RVISOR_SYSTRAP_PATCH=0` in the
    /// environment turns patching off (A/B runs of the whole warden).
    fn default() -> Self {
        let off = std::env::var_os("RVISOR_SYSTRAP_PATCH").is_some_and(|v| v == "0");
        Self::with_spin_ns(Self::DEFAULT_SPIN_NS).with_patch_threshold(if off {
            0
        } else {
            Self::DEFAULT_PATCH_THRESHOLD
        })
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
        assert_eq!(
            SeccompTrapConfig::pure_futex().patch_threshold,
            SeccompTrapConfig::DEFAULT_PATCH_THRESHOLD
        );
        assert_eq!(
            SeccompTrapConfig::pure_futex()
                .with_patch_threshold(0)
                .patch_threshold,
            0
        );
    }
}
