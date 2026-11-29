#![forbid(unsafe_code)]

//! Architecture-specific definitions for rvisor.
//!
//! `arm64` and `x86_64` are peer implementations of [`Arch`]. All
//! architecture-specific state (registers including thread pointer, FP state
//! container, syscall numbers, signal frames, ELF/auxv stack builder, and Rule
//! H2 guest address-space layout) lives here and compiles cleanly on macOS
//! arm64, Linux arm64, and Linux x86-64.

use core::fmt;

use rvisor_kernel_abi::signal::{SigSet, SignalStack};

pub mod arm64;
pub mod layout;
pub mod stack;
pub mod x86_64;

pub use layout::{AddressRange, AddressSpaceLayout};

/// Supported target guest architectures.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum ArchKind {
    Arm64 = 1,
    X86_64 = 2,
}

/// Layout and feature descriptor for an architecture's live FP/SIMD/XSAVE state buffer.
///
/// Stored separately from general registers (`Regs`) so variable-sized x86-64
/// XSAVE areas (e.g. AVX-512) do not bloat `Regs` or ride along by value on
/// every `Platform::run`. Snapshots record `feature_mask` alongside the saved
/// FP buffer.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(C)]
pub struct FpStateLayout {
    /// Byte size of the FP/SIMD/XSAVE state buffer.
    pub size: u32,
    /// Required byte alignment of the buffer (e.g. 16 for arm64 FPSIMD / x86 FXSAVE, 64 for XSAVE).
    pub align: u32,
    /// Architecture-defined feature mask covered by the buffer (e.g. XCR0 on x86-64, FPSIMD/SVE flags on arm64).
    pub feature_mask: u64,
}

/// Errors returned when constructing or parsing an architecture signal frame.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SignalFrameError {
    /// Stack pointer underflowed, overflowed, or exited the user-mappable / altstack region.
    StackOverflow,
    /// Provided byte slice is too small for the signal frame or its referenced records.
    BufferTooSmall,
    /// Signal frame, `mcontext`, or FP-state address violates ABI alignment requirements.
    MisalignedAddress,
    /// Saved instruction pointer, stack pointer, handler, restorer, or FP pointer is not a valid user address.
    InvalidAddress,
    /// Saved processor state or segment selector contains disallowed privilege bits.
    InvalidProcessorState,
    /// Saved FP/SIMD record header, size, or trailing magic is invalid or corrupted.
    InvalidFpState,
}

impl fmt::Display for SignalFrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StackOverflow => {
                write!(f, "signal frame overflows stack or user-mappable region")
            }
            Self::BufferTooSmall => write!(f, "buffer too small for signal frame"),
            Self::MisalignedAddress => write!(f, "signal frame or FP state address is misaligned"),
            Self::InvalidAddress => {
                write!(f, "invalid or non-canonical user address in signal frame")
            }
            Self::InvalidProcessorState => write!(f, "disallowed processor state in signal frame"),
            Self::InvalidFpState => write!(f, "invalid or corrupted FP state in signal frame"),
        }
    }
}

impl std::error::Error for SignalFrameError {}

/// State restored from a guest signal frame during `rt_sigreturn`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RestoredSignalState<R, F> {
    pub regs: R,
    pub fp: F,
    pub sigmask: SigSet,
    pub altstack: SignalStack,
}

/// Architecture abstraction implemented per guest ISA (`arm64` and `x86_64`).
pub trait Arch: Copy + Clone + 'static {
    const KIND: ArchKind;
    const ELF_MACHINE: u16;
    const PAGE_SIZE: u64;
    const SYSCALL_INSN_LEN: u64;
    const LAYOUT: AddressSpaceLayout;
    /// `AT_PLATFORM` string placed on the initial guest stack (e.g. `"aarch64"`, `"x86_64"`).
    const PLATFORM_NAME: &'static str;
    /// Machine code bytes mapped at `LAYOUT.sigreturn_trampoline_addr` for handlers without `SA_RESTORER`.
    const SIGRETURN_TRAMPOLINE: &'static [u8];
    /// Size in bytes of the ABI red zone below `sp` skipped before signal frame allocation.
    const RED_ZONE_SIZE: u64;
    /// Default architectural FP/SIMD state buffer layout.
    const DEFAULT_FP_LAYOUT: FpStateLayout;

    /// General-purpose registers + thread pointer passed across `Platform::run` (no inline FP state).
    type Regs: Copy + Clone + Default + Eq + core::fmt::Debug + Send + Sync + 'static;
    /// Base architectural floating-point / SIMD register container stored separately from `Regs`.
    type FpState: Copy + Clone + Default + Eq + core::fmt::Debug + Send + Sync + 'static;
    /// Architecture-defined guest-observable CPU feature descriptor for vCPU configuration and snapshots.
    type CpuFeatures: Copy + Clone + Default + Eq + core::fmt::Debug + Send + Sync + 'static;

    /// Build clean initial user-mode general register state for execution at `entry` with stack pointer `sp`.
    fn init_user_regs(entry: u64, sp: u64) -> Self::Regs;

    /// Build clean initial user-mode floating-point / SIMD state.
    fn init_fp_state() -> Self::FpState;

    fn syscall_nr(regs: &Self::Regs) -> u64;
    fn syscall_args(regs: &Self::Regs) -> [u64; 6];
    fn syscall_ret(regs: &Self::Regs) -> u64;
    fn set_syscall_ret(regs: &mut Self::Regs, value: u64);
    fn ip(regs: &Self::Regs) -> u64;
    fn set_ip(regs: &mut Self::Regs, value: u64);
    fn sp(regs: &Self::Regs) -> u64;
    fn set_sp(regs: &mut Self::Regs, value: u64);
    fn tls(regs: &Self::Regs) -> u64;
    fn set_tls(regs: &mut Self::Regs, value: u64);

    /// Snapshot architecture-specific syscall-entry register state for potential restart.
    fn save_syscall_restart_state(regs: &mut Self::Regs);
    /// Rewind IP by `SYSCALL_INSN_LEN` and restore registers to re-execute the interrupted syscall.
    fn prepare_syscall_restart(regs: &mut Self::Regs);
    /// Rewind IP by `SYSCALL_INSN_LEN` and redirect execution to `SYS_RESTART_SYSCALL`.
    fn prepare_restart_syscall_block(regs: &mut Self::Regs);
}

/// Active guest architecture matching the compilation target (`x86_64` on x86-64
/// hosts, `arm64` otherwise so macOS arm64 and Linux arm64 target arm64).
#[cfg(target_arch = "x86_64")]
pub type ActiveArch = x86_64::X86_64;

#[cfg(not(target_arch = "x86_64"))]
pub type ActiveArch = arm64::Arm64;

/// Syscall numbers for [`ActiveArch`].
#[cfg(target_arch = "x86_64")]
pub use x86_64::syscall;

/// Syscall numbers for [`ActiveArch`].
#[cfg(not(target_arch = "x86_64"))]
pub use arm64::syscall;

/// Active guest general register container (general registers and thread pointer; FP state is stored separately).
pub type Regs = <ActiveArch as Arch>::Regs;

/// Active guest floating-point / SIMD register container.
pub type FpState = <ActiveArch as Arch>::FpState;

/// Active guest CPU feature descriptor.
pub type CpuFeatures = <ActiveArch as Arch>::CpuFeatures;
