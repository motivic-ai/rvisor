//! Shared `seccomp-trap` (`systrap`) platform configuration and architecture
//! backend exports.
//!
//! Guest address spaces run inside isolated stub processes pinned strictly
//! inside the architecture's Rule H2 `stub_reserved` window, communicating with
//! the warden over shared memory (spin-before-futex fast path) with zero
//! `ptrace` involvement on the hot path.
//!
//! Architecture-specific implementations live beside one another (`x86_64.rs`
//! and `arm64/`) while sharing [`SeccompTrapConfig`] and `common`.
//!
//! ## Stub pool defaults (x86-64 vs arm64)
//!
//! Both architectures implement the pre-booted stub pool (`stub_pool_size`,
//! capped at [`SeccompTrapConfig::MAX_STUB_POOL_SIZE`] and overridable via
//! `RVISOR_SYSTRAP_STUB_POOL=N`):
//! - On x86-64, [`SeccompTrapConfig::DEFAULT_STUB_POOL_SIZE`] is `1`
//!   (`BENCHMARKS.md`, "x86-64 `SeccompTrapPlatform` fresh-stub pool").
//! - On arm64, [`SeccompTrapConfig::DEFAULT_STUB_POOL_SIZE`] is `0`
//!   (`BENCHMARKS.md`, #1756 / #1757: arm64 `fork_cost` showed wall-time
//!   savings at a CPU-time cost that is not worth enabling unconditionally by
//!   default; callers can opt in via [`SeccompTrapConfig::with_stub_pool_size`]
//!   or `RVISOR_SYSTRAP_STUB_POOL=N`).

#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
pub(super) mod common;

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub mod arm64;

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub use arm64::{
    LIVE_STUB_ARCH_ARM64, LIVE_STUB_EXPORT_MAGIC, LIVE_STUB_EXPORT_VERSION, LIVE_STUB_FD_COUNT,
    LIVE_STUB_LIFELINE_SOCKET_PEEK, LiveStubExportV1, LiveStubSlotV1, SeccompTrapPlatform,
    StagedLiveSpace, stub_abi_digest,
};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod x86_64;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use x86_64::{
    LIVE_STUB_ARCH_X86_64, LIVE_STUB_EXPORT_MAGIC, LIVE_STUB_EXPORT_VERSION, LIVE_STUB_FD_COUNT,
    LIVE_STUB_LIFELINE_SOCKET_PEEK, LiveStubExportV1, LiveStubSlotV1, LiveStubUtMapV1,
    SeccompTrapPlatform, StagedLiveSpace, stub_abi_digest,
};

/// Configuration knobs for `SeccompTrapPlatform`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SeccompTrapConfig {
    /// Duration (in nanoseconds) that the warden and stub busy-spin on
    /// shared-memory handoff atomics before falling back to cross-process
    /// `FUTEX_WAIT` / `FUTEX_WAKE`.
    ///
    /// Setting `spin_ns = 0` disables busy-spinning completely (pure futex mode).
    pub spin_ns: u64,
    /// Spin only while spinning pays: after `n` consecutive timed-out spins a warden
    /// waiter sleeps without spinning for its next `2^n - 1` waits (`n` capped), and
    /// the stub spins only while the warden does and the warden's last turnaround
    /// fit in `spin_ns`. A fixed spin wastes the whole window whenever warden and stub
    /// cannot run at once (one CPU, CPU quota, oversubscribed host; `BENCHMARKS.md`,
    /// `systrap_wait`).
    pub adaptive: bool,
    /// x86-64 syscall-site patching: a `mov $nr, %eax; syscall` site that traps this many
    /// times is rewritten into a jump to stub code that skips `SIGSYS` + `rt_sigreturn`.
    /// `0` disables patching (also when the host lacks `FSGSBASE`). arm64 ignores it.
    pub patch_threshold: u32,
    /// Transferable stub lifeline probe period in nanoseconds for live warden handover.
    ///
    /// When `0` (default), stubs use `PR_SET_PDEATHSIG(SIGKILL)` with zero idle wakeups
    /// and cannot survive warden exit for live handover. When non-zero, stubs skip
    /// `PR_SET_PDEATHSIG` on the stub leader and probe their control socket every
    /// `handover_lifeline_ns` nanoseconds, exiting on EOF once the last warden holding
    /// the socket exits.
    pub handover_lifeline_ns: u64,
    /// Target number of pre-booted, unused stub processes kept ready for
    /// `new_address_space`, capped at [`Self::MAX_STUB_POOL_SIZE`] (`8`).
    ///
    /// `0` disables the pool and spawns no refill thread.
    /// With a non-zero [`Self::handover_lifeline_ns`], each pooled stub probes its
    /// lifeline at that period like a stub in use, so an idle pool is not free of
    /// wake-ups.
    pub stub_pool_size: usize,
}

fn env_stub_pool_size() -> Option<usize> {
    static ENV: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *ENV.get_or_init(|| {
        crate::env_parse::read_stub_pool_env(
            "RVISOR_SYSTRAP_STUB_POOL",
            SeccompTrapConfig::MAX_STUB_POOL_SIZE,
        )
    })
}

impl SeccompTrapConfig {
    /// Default spin window before futex fallback (`systrap_wait` in `BENCHMARKS.md`).
    pub const DEFAULT_SPIN_NS: u64 = 50_000;

    /// Default number of traps before a syscall site is patched.
    pub const DEFAULT_PATCH_THRESHOLD: u32 = 16;

    /// Maximum number of pre-booted stubs kept in the systrap stub pool.
    pub const MAX_STUB_POOL_SIZE: usize = 8;

    /// Default number of pre-booted stubs kept in the systrap stub pool (`1` on x86-64,
    /// see `BENCHMARKS.md`, "x86-64 `SeccompTrapPlatform` fresh-stub pool"; `0` on arm64).
    #[cfg(target_arch = "x86_64")]
    pub const DEFAULT_STUB_POOL_SIZE: usize = 1;
    /// Default number of pre-booted stubs kept in the systrap stub pool (`1` on x86-64,
    /// see `BENCHMARKS.md`, "x86-64 `SeccompTrapPlatform` fresh-stub pool"; `0` on arm64).
    #[cfg(not(target_arch = "x86_64"))]
    pub const DEFAULT_STUB_POOL_SIZE: usize = 0;

    /// Pure-futex configuration (`spin_ns = 0`, zero busy-spinning).
    #[inline]
    pub const fn pure_futex() -> Self {
        Self::with_spin_ns(0)
    }

    /// Fixed spin-then-futex configuration with an explicit spin window in nanoseconds.
    #[inline]
    pub const fn with_spin_ns(spin_ns: u64) -> Self {
        Self {
            spin_ns,
            adaptive: false,
            patch_threshold: Self::DEFAULT_PATCH_THRESHOLD,
            handover_lifeline_ns: 0,
            stub_pool_size: Self::DEFAULT_STUB_POOL_SIZE,
        }
    }

    /// Adaptive spin-then-futex configuration (see [`Self::adaptive`]).
    #[inline]
    pub const fn adaptive_spin_ns(spin_ns: u64) -> Self {
        Self {
            adaptive: true,
            ..Self::with_spin_ns(spin_ns)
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

    /// Enable (non-zero) or disable (`0`) the transferable stub lifeline for live
    /// warden handover (see [`Self::handover_lifeline_ns`]).
    #[inline]
    pub const fn with_handover_lifeline_ns(self, ns: u64) -> Self {
        Self {
            handover_lifeline_ns: ns,
            ..self
        }
    }

    /// Set the stub pool target size (`0` = off, capped at [`Self::MAX_STUB_POOL_SIZE`]).
    #[inline]
    pub const fn with_stub_pool_size(self, size: usize) -> Self {
        let capped = if size > Self::MAX_STUB_POOL_SIZE {
            Self::MAX_STUB_POOL_SIZE
        } else {
            size
        };
        Self {
            stub_pool_size: capped,
            ..self
        }
    }
}

impl Default for SeccompTrapConfig {
    /// Adaptive spin window [`Self::DEFAULT_SPIN_NS`] and patching after
    /// [`Self::DEFAULT_PATCH_THRESHOLD`] traps.
    ///
    /// Environment overrides:
    /// - `RVISOR_SYSTRAP_PATCH`: boolean (`0`/`false`/`off`/`no` disables patching,
    ///   `1`/`true`/`on`/`yes` enables it; invalid values warn and fall back to the default).
    /// - `RVISOR_SYSTRAP_STUB_POOL`: non-negative integer overriding the stub pool target
    ///   (capped at [`Self::MAX_STUB_POOL_SIZE`]; invalid values warn and fall back to
    ///   [`Self::DEFAULT_STUB_POOL_SIZE`]).
    fn default() -> Self {
        let patch_enabled = crate::env_parse::read_bool_env("RVISOR_SYSTRAP_PATCH").unwrap_or(true);
        let stub_pool_size = env_stub_pool_size().unwrap_or(Self::DEFAULT_STUB_POOL_SIZE);
        Self::adaptive_spin_ns(Self::DEFAULT_SPIN_NS)
            .with_patch_threshold(if patch_enabled {
                Self::DEFAULT_PATCH_THRESHOLD
            } else {
                0
            })
            .with_stub_pool_size(stub_pool_size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_constructors_and_default() {
        let def = SeccompTrapConfig::default();
        assert_eq!(def.spin_ns, SeccompTrapConfig::DEFAULT_SPIN_NS);
        assert!(def.adaptive);
        assert!(!SeccompTrapConfig::with_spin_ns(10_000).adaptive);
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
        assert_eq!(def.handover_lifeline_ns, 0);
        assert_eq!(
            def.with_handover_lifeline_ns(100_000_000)
                .handover_lifeline_ns,
            100_000_000
        );
        assert_eq!(
            SeccompTrapConfig::pure_futex().stub_pool_size,
            SeccompTrapConfig::DEFAULT_STUB_POOL_SIZE
        );
        assert_eq!(def.with_stub_pool_size(0).stub_pool_size, 0);
        assert_eq!(def.with_stub_pool_size(3).stub_pool_size, 3);
        assert_eq!(
            def.with_stub_pool_size(100).stub_pool_size,
            SeccompTrapConfig::MAX_STUB_POOL_SIZE
        );
        assert!(def.stub_pool_size <= SeccompTrapConfig::MAX_STUB_POOL_SIZE);
        #[cfg(target_arch = "x86_64")]
        assert_eq!(SeccompTrapConfig::DEFAULT_STUB_POOL_SIZE, 1);
        #[cfg(target_arch = "aarch64")]
        assert_eq!(SeccompTrapConfig::DEFAULT_STUB_POOL_SIZE, 0);
    }
}
