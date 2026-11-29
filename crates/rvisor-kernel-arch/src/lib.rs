#![forbid(unsafe_code)]

//! Architecture-specific definitions for rvisor.
//!
//! `arm64` is the first target architecture. All architecture-specific state
//! (registers including thread pointer, FP state container, syscall numbers,
//! signal frames, ELF/auxv constants, and Rule H2 guest address-space layout)
//! lives here, shaped so `x86_64` can be added as a second module implementing
//! [`Arch`].

pub mod arm64;
pub mod layout;

pub use layout::{AddressRange, AddressSpaceLayout};

/// Supported target guest architectures.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum ArchKind {
    Arm64 = 1,
    X86_64 = 2,
}

/// Architecture abstraction implemented per guest ISA (`arm64` first, `x86_64` second).
pub trait Arch: Copy + Clone + 'static {
    const KIND: ArchKind;
    const ELF_MACHINE: u16;
    const PAGE_SIZE: u64;
    const SYSCALL_INSN_LEN: u64;
    const LAYOUT: AddressSpaceLayout;

    type Regs: Copy + Clone + Default + Eq + core::fmt::Debug + Send + Sync + 'static;
    type FpState: Copy + Clone + Default + Eq + core::fmt::Debug + Send + Sync + 'static;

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
