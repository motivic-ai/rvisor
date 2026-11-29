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
pub struct RestoredSignalState<R> {
    pub regs: R,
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

    type Regs: Copy + Clone + Default + Eq + core::fmt::Debug + Send + Sync + 'static;
    type FpState: Copy + Clone + Default + Eq + core::fmt::Debug + Send + Sync + 'static;

    /// Build clean initial user-mode register state for execution at `entry` with stack pointer `sp`.
    fn init_user_regs(entry: u64, sp: u64) -> Self::Regs;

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

    fn fp_state(regs: &Self::Regs) -> &Self::FpState;
    fn fp_state_mut(regs: &mut Self::Regs) -> &mut Self::FpState;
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

/// Active guest register container (general registers, thread pointer, and FP state).
pub type Regs = <ActiveArch as Arch>::Regs;

/// Active guest floating-point / SIMD register container.
pub type FpState = <ActiveArch as Arch>::FpState;
