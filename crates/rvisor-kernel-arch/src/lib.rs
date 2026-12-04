#![forbid(unsafe_code)]

//! Architecture-specific definitions for rvisor (`arm64` and `x86_64`).
//!
//! Both [`arm64`] and [`x86_64`] compile unconditionally on every host so
//! pure-data tests (register layouts, syscall tables, signal frames, ELF/stack
//! setup, Rule H2 address-space layouts, and CPU feature masks) run everywhere.
//! [`ActiveArch`], [`Regs`], [`FpState`], [`CpuFeatures`], and [`syscall`]
//! select the host/target architecture at compile time via `target_arch`.
//!
//! Floating-point / SIMD / XSAVE state (`FpState`) is stored separately from
//! general registers (`Regs`) and transferred lazily through `Platform::get_fp_state`
//! / `Platform::set_fp_state` rather than copied on every `Platform::run` trap.

use core::fmt;
use rvisor_kernel_abi::signal::{SigSet, SignalStack};

pub mod arm64;
pub mod layout;
pub(crate) mod le;
pub mod stack;
pub mod x86_64;

pub use layout::{
    AddressRange, AddressSpaceLayout, VDSO_CODE_PAGE_OFFSET, VDSO_GUARD_PAGE_OFFSET,
    VDSO_VVAR_PAGE_OFFSET,
};

/// Supported target guest architectures.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum ArchKind {
    Arm64 = 1,
    X86_64 = 2,
}

/// Byte layout and feature mask of the architecture/platform floating-point /
/// SIMD / XSAVE register buffer transferred by `Platform::get_fp_state` and
/// `Platform::set_fp_state`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct FpStateLayout {
    /// Required buffer size in bytes (e.g. 528 on arm64 FPSIMD, 512 for x86-64 FXSAVE,
    /// or `xsave_size` for extended x86-64 XSAVE).
    pub size: u32,
    /// Required buffer alignment in bytes (16 for FPSIMD/FXSAVE, 64 for XSAVE).
    pub align: u32,
    /// Architecture-specific feature bitmask (e.g. XCR0 on x86-64, FPSIMD/SVE mask on arm64).
    pub feature_mask: u64,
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
    /// Non-canonical or out-of-bounds guest virtual address in signal frame / delivery.
    InvalidAddress(u64),
    /// Malformed or invalid floating-point / XSTATE buffer in a signal frame.
    InvalidFpState,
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
            Self::InvalidAddress(addr) => write!(
                f,
                "invalid or non-canonical guest address {addr:#018x} in signal frame"
            ),
            Self::InvalidFpState => {
                write!(f, "malformed floating-point/XSTATE record in signal frame")
            }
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
///
/// The signal handler enters with clean default FP/SIMD state (`FpState::default()`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuiltSignalFrame<R> {
    /// Guest virtual addresses and sizes for the constructed frame.
    pub layout: SignalFrameLayout,
    /// Serialized `rt_sigframe` bytes to copy out to `layout.frame_addr`.
    pub bytes: Vec<u8>,
    /// General register state configured to enter the guest signal handler.
    pub handler_regs: R,
}

/// Context restored from a guest `rt_sigframe` during `rt_sigreturn`.
///
/// General registers (`regs`) and floating-point/SIMD state (`fp`) are returned
/// separately so callers can apply `fp` lazily via `Platform::set_fp_state`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RestoredSignalState<R, F> {
    /// Restored guest general CPU registers (IP, SP, validated processor state,
    /// preserved TLS register).
    pub regs: R,
    /// Restored guest floating-point / SIMD state.
    pub fp: F,
    /// Signal mask read from `ucontext_t.uc_sigmask`.
    pub sigmask: SigSet,
    /// Alternate signal stack read from `ucontext_t.uc_stack`.
    pub altstack: SignalStack,
}

/// Architecture abstraction implemented per guest ISA (`arm64` and `x86_64`).
pub trait Arch: Copy + Clone + 'static {
    const KIND: ArchKind;
    const PLATFORM_NAME: &'static str;
    const ELF_MACHINE: u16;
    const PAGE_SIZE: u64;
    const SYSCALL_INSN_LEN: u64;
    const RED_ZONE_SIZE: u64;
    const SIGRETURN_TRAMPOLINE: &'static [u8];
    const LAYOUT: AddressSpaceLayout;
    const DEFAULT_FP_LAYOUT: FpStateLayout;

    /// General-purpose registers + thread pointer passed across `Platform::run`.
    /// Does NOT embed floating-point / SIMD / XSAVE state.
    type Regs: Copy + Clone + Default + Eq + core::fmt::Debug + Send + Sync + 'static;
    /// Separate floating-point / SIMD state container.
    type FpState: Copy + Clone + Default + Eq + core::fmt::Debug + Send + Sync + 'static;
    /// Architecture-specific guest-observable CPU feature descriptor.
    type CpuFeatures: Copy + Clone + Default + Eq + core::fmt::Debug + Send + Sync + 'static;

    fn init_user_regs(entry: u64, sp: u64) -> Self::Regs;
    fn syscall_nr(regs: &Self::Regs) -> u64;
    fn syscall_args(regs: &Self::Regs) -> [u64; 6];
    fn syscall_ret(regs: &Self::Regs) -> u64;
    fn set_syscall_ret(regs: &mut Self::Regs, value: u64);

    /// Preserve any register needed for syscall restart immediately after
    /// `Platform::run` returns `Ok(Exit::Syscall)`.
    ///
    /// Contract: `Platform::run` guarantees `Self::syscall_nr(&regs)` is already
    /// populated upon `Exit::Syscall` (e.g. `orig_rax` on x86-64, where Linux
    /// `PTRACE_SYSEMU` overwrites `rax` with `-ENOSYS`). Therefore this snapshots
    /// `x0 -> orig_x0` on arm64 and is a no-op on x86-64.
    fn save_syscall_restart_state(regs: &mut Self::Regs);

    fn prepare_syscall_restart(regs: &mut Self::Regs);
    fn prepare_restart_syscall_block(regs: &mut Self::Regs);
    fn ip(regs: &Self::Regs) -> u64;
    fn set_ip(regs: &mut Self::Regs, value: u64);
    fn sp(regs: &Self::Regs) -> u64;
    fn set_sp(regs: &mut Self::Regs, value: u64);
    fn tls(regs: &Self::Regs) -> u64;
    fn set_tls(regs: &mut Self::Regs, value: u64);
}

/// Active guest architecture selected by `target_arch`: `x86_64::X86_64` on x86-64
/// targets, `arm64::Arm64` on aarch64 and other targets.
#[cfg(target_arch = "x86_64")]
pub type ActiveArch = x86_64::X86_64;
#[cfg(not(target_arch = "x86_64"))]
pub type ActiveArch = arm64::Arm64;

/// Active guest general-purpose register container (excluding FP/SIMD state).
pub type Regs = <ActiveArch as Arch>::Regs;

/// Active guest floating-point / SIMD register container.
pub type FpState = <ActiveArch as Arch>::FpState;

/// Active guest CPU feature baseline descriptor.
pub type CpuFeatures = <ActiveArch as Arch>::CpuFeatures;

#[cfg(not(target_arch = "x86_64"))]
pub use arm64::syscall;
/// Active guest Linux syscall numbers (`x86_64::syscall` on x86-64, `arm64::syscall` elsewhere).
#[cfg(target_arch = "x86_64")]
pub use x86_64::syscall;
