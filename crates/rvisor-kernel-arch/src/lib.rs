#![forbid(unsafe_code)]

//! Architecture-specific definitions for rvisor.
//!
//! `arm64` is the first target architecture. All architecture-specific state
//! (registers including thread pointer, FP state container, syscall numbers,
//! signal frames, ELF/auxv constants, and Rule H2 guest address-space layout)
//! lives here, shaped so `x86_64` can be added as a second module implementing
//! [`Arch`].

use core::fmt;
use rvisor_kernel_abi::signal::{SigSet, SignalStack};

pub mod arm64;
pub mod layout;
pub mod stack;

pub use layout::{AddressRange, AddressSpaceLayout};

/// Supported target guest architectures.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum ArchKind {
    Arm64 = 1,
    X86_64 = 2,
}

/// Errors returned when constructing or parsing a guest `rt_sigframe`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SignalFrameError {
    /// Target stack pointer underflowed or could not hold the signal frame.
    StackOverflow,
    /// `SA_ONSTACK` alternate signal stack is active but too small for the signal frame.
    AltStackTooSmall,
    /// Provided buffer is too small for the architecture's `rt_sigframe` or `ucontext_t`.
    BufferTooSmall { expected: usize, actual: usize },
    /// Frame address or sub-structure address does not satisfy required alignment.
    Misaligned { addr: u64, align: u64 },
    /// Malformed or truncated extension context record (e.g., `_aarch64_ctx` on arm64).
    MalformedContextRecord { offset: usize },
    /// Missing terminating `(0, 0)` end marker in the architecture context record chain.
    MissingEndMarker,
    /// Duplicate context record encountered where only one is permitted.
    DuplicateRecord { magic: u32 },
    /// Required floating-point / SIMD context record is missing.
    MissingFpState,
    /// Saved processor state flags (`PSTATE` on arm64, `RFLAGS` on x86-64) contain forbidden bits.
    InvalidProcessorState(u64),
    /// Signal number is outside the valid Linux signal range (`1..=64`).
    InvalidSignal(i32),
}

impl fmt::Display for SignalFrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StackOverflow => write!(f, "signal frame overflows target guest stack"),
            Self::AltStackTooSmall => {
                write!(f, "alternate signal stack is too small for rt_sigframe")
            }
            Self::BufferTooSmall { expected, actual } => write!(
                f,
                "signal frame buffer too small: expected at least {expected} bytes, got {actual}"
            ),
            Self::Misaligned { addr, align } => write!(
                f,
                "signal frame address {addr:#x} is not aligned to {align} bytes"
            ),
            Self::MalformedContextRecord { offset } => write!(
                f,
                "malformed signal context extension record at offset {offset}"
            ),
            Self::MissingEndMarker => {
                write!(
                    f,
                    "missing (0, 0) end marker in signal context record chain"
                )
            }
            Self::DuplicateRecord { magic } => write!(
                f,
                "duplicate signal context record with magic {magic:#010x}"
            ),
            Self::MissingFpState => write!(f, "missing floating-point/SIMD state in signal frame"),
            Self::InvalidProcessorState(state) => write!(
                f,
                "invalid or privileged processor state {state:#018x} in signal frame"
            ),
            Self::InvalidSignal(signo) => write!(f, "invalid Linux signal number {signo}"),
        }
    }
}

impl core::error::Error for SignalFrameError {}

/// Guest virtual addresses and metadata for a constructed `rt_sigframe`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SignalFrameLayout {
    /// Base guest virtual address of the `rt_sigframe` (installed as handler `sp`).
    pub frame_addr: u64,
    /// Total serialized size in bytes of the `rt_sigframe`.
    pub frame_size: usize,
    /// Guest virtual address of `siginfo_t` passed to the signal handler.
    pub info_addr: u64,
    /// Guest virtual address of `ucontext_t` passed to the signal handler.
    pub ucontext_addr: u64,
    /// Signal-return restorer address (`sa_restorer` if `SA_RESTORER`, else fixed trampoline).
    pub restorer_addr: u64,
    /// Whether the signal frame was placed on the alternate signal stack (`SA_ONSTACK`).
    pub on_altstack: bool,
}

/// Complete output of building a guest `rt_sigframe` ready for copy-out and handler entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuiltSignalFrame<R> {
    /// Guest virtual addresses and sizes for the constructed frame.
    pub layout: SignalFrameLayout,
    /// Serialized `rt_sigframe` bytes to copy out to `layout.frame_addr`.
    pub bytes: Vec<u8>,
    /// Register state configured to enter the guest signal handler.
    pub handler_regs: R,
}

/// Context restored from a guest `rt_sigframe` during `rt_sigreturn`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RestoredSignalState<R> {
    /// Restored guest CPU registers (general registers, IP, SP, validated processor state,
    /// preserved TLS register, and FP/SIMD state).
    pub regs: R,
    /// Signal mask read from `ucontext_t.uc_sigmask`.
    pub sigmask: SigSet,
    /// Alternate signal stack read from `ucontext_t.uc_stack`.
    pub altstack: SignalStack,
}

/// Architecture abstraction implemented per guest ISA (`arm64` first, `x86_64` second).
pub trait Arch: Copy + Clone + 'static {
    const KIND: ArchKind;
    const PLATFORM_NAME: &'static str;
    const ELF_MACHINE: u16;
    const PAGE_SIZE: u64;
    const SYSCALL_INSN_LEN: u64;
    const RED_ZONE_SIZE: u64;
    const SIGRETURN_TRAMPOLINE: &'static [u8];
    const LAYOUT: AddressSpaceLayout;

    type Regs: Copy + Clone + Default + Eq + core::fmt::Debug + Send + Sync + 'static;
    type FpState: Copy + Clone + Default + Eq + core::fmt::Debug + Send + Sync + 'static;

    fn init_user_regs(entry: u64, sp: u64) -> Self::Regs;
    fn syscall_nr(regs: &Self::Regs) -> u64;
    fn syscall_args(regs: &Self::Regs) -> [u64; 6];
    fn syscall_ret(regs: &Self::Regs) -> u64;
    fn set_syscall_ret(regs: &mut Self::Regs, value: u64);
    fn save_syscall_restart_state(regs: &mut Self::Regs);
    fn prepare_syscall_restart(regs: &mut Self::Regs);
    fn prepare_restart_syscall_block(regs: &mut Self::Regs);
    fn ip(regs: &Self::Regs) -> u64;
    fn set_ip(regs: &mut Self::Regs, value: u64);
    fn sp(regs: &Self::Regs) -> u64;
    fn set_sp(regs: &mut Self::Regs, value: u64);
    fn tls(regs: &Self::Regs) -> u64;
    fn set_tls(regs: &mut Self::Regs, value: u64);
    fn fp_state(regs: &Self::Regs) -> &Self::FpState;
    fn fp_state_mut(regs: &mut Self::Regs) -> &mut Self::FpState;
}

/// Active guest architecture for G1 (arm64 first).
///
/// Always available regardless of host CPU architecture so the full workspace
/// builds and unit-tests on macOS arm64, Linux arm64, and Linux x86-64.
pub type ActiveArch = arm64::Arm64;

/// Active guest register container (general registers, thread pointer, and FP state).
pub type Regs = <ActiveArch as Arch>::Regs;

/// Active guest floating-point / SIMD register container.
pub type FpState = <ActiveArch as Arch>::FpState;

/// Active guest Linux syscall numbers.
pub use arm64::syscall;
