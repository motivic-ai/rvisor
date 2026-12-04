//! x86-64 (`amd64`) Linux architecture definitions.
//!
//! Peer implementation of [`Arch`] alongside [`crate::arm64::Arm64`], covering:
//! - Rule H2 guest address-space layout ([`X86_64_LAYOUT`]) within the 47-bit canonical user VA ceiling
//! - Exact Linux UAPI `struct user_regs_struct` ([`UserRegs`], 216 bytes) and 16-byte-aligned
//!   512-byte FXSAVE area ([`FpState`]) with zero implicit padding
//! - Linux x86-64 syscall numbers ([`syscall`]) verified against `uapi/asm/unistd_64.h`
//! - Signal-return trampoline bytes ([`SIGRETURN_TRAMPOLINE`]: `movq $15, %rax; syscall`)
//! - Linux x86-64 `rt_sigframe` construction and parsing ([`build_rt_sigframe`], [`parse_rt_sigframe`])
//! - Syscall restart helpers (`orig_rax` capture and 2-byte `rip` rewind)

use rvisor_kernel_abi::elf::EM_X86_64;

use crate::layout::{AddressRange, AddressSpaceLayout};
use crate::{Arch, ArchKind, FpStateLayout};

mod cpuid;
mod regs;
pub mod signal;
pub mod syscall;
mod xsave;

pub use cpuid::{CpuFeatures, cpuid_guest};
pub use regs::{Regs, UserRegs, arch_prctl, eflags, regset};
pub use signal::{
    BuiltSignalFrame, RT_SIGFRAME_HEADER_SIZE, SigContext, UC_FP_XSTATE, UC_SIGCONTEXT_SS,
    UC_STRICT_RESTORE_SS, UContext, build_rt_sigframe, build_rt_sigframe_xsave, parse_rt_sigframe,
    parse_rt_sigframe_split, rt_sigframe_max_size,
};
pub use xsave::{
    DEFAULT_FP_LAYOUT, FP_STATE_ALIGN, FP_SW_FRAME_OFFSET, FP_XSTATE_MAGIC1, FP_XSTATE_MAGIC2,
    FP_XSTATE_MAGIC2_SIZE, FPSTATE_TOTAL_SIZE, FXSAVE_FP_LAYOUT, FXSAVE_REGS_SIZE, FpState,
    FpxSwBytes, XFEATURE_MASK_APX, XFEATURE_MASK_AVX512, XFEATURE_MASK_FP, XFEATURE_MASK_FPSSE,
    XFEATURE_MASK_HI16_ZMM, XFEATURE_MASK_OPMASK, XFEATURE_MASK_PKRU, XFEATURE_MASK_SSE,
    XFEATURE_MASK_VECTOR, XFEATURE_MASK_YMM, XFEATURE_MASK_ZMM_HI256, XSAVE_XSTATE_BV_OFFSET,
    XSTATE_HEADER_SIZE, XSTATE_MIN_SIZE, XstateHeader, sigframe_xstate_size, xsave_fp_layout,
    xsave_image, xsave_image_from_sigframe,
};

/// Guest page size on x86-64 (4 KiB).
pub const PAGE_SIZE: u64 = 4096;

/// Width in bytes of an x86-64 `syscall` instruction (`0x0f 0x05`).
pub const SYSCALL_INSN_LEN: u64 = 2;

/// `AT_PLATFORM` string on Linux x86-64.
pub const PLATFORM_NAME: &str = "x86_64";

/// System V AMD64 ABI red zone size below `%rsp` (128 bytes).
pub const RED_ZONE_SIZE: u64 = 128;

/// Exclusive 47-bit canonical user virtual address ceiling on x86-64 (`1 << 47`).
pub const CANONICAL_USER_MAX: u64 = 0x0000_8000_0000_0000;

/// Guest ring-3 64-bit code segment selector (`__USER_CS`).
pub const USER_CS: u64 = 0x33;
/// Guest ring-3 data/stack segment selector (`__USER_DS`).
pub const USER_DS: u64 = 0x2b;
/// Guest ring-3 32-bit compatibility code segment selector (`__USER32_CS`).
pub const USER32_CS: u64 = 0x23;

/// Machine code bytes mapped at `X86_64_LAYOUT.sigreturn_trampoline_addr`:
/// `movq $15, %rax` (`48 c7 c0 0f 00 00 00`); `syscall` (`0f 05`).
///
/// Matches the canonical glibc/Linux x86-64 signal restorer sequence recognized
/// by GDB and `libgcc` unwinders.
pub const SIGRETURN_TRAMPOLINE_BYTES: [u8; 9] =
    [0x48, 0xc7, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x0f, 0x05];

/// Slice view of [`SIGRETURN_TRAMPOLINE_BYTES`].
pub const SIGRETURN_TRAMPOLINE: &[u8] = &SIGRETURN_TRAMPOLINE_BYTES;

/// Returns `true` if `addr` is a canonical 47-bit x86-64 user virtual address
/// (`addr < 0x0000_8000_0000_0000`).
pub const fn is_canonical_user_addr(addr: u64) -> bool {
    addr < CANONICAL_USER_MAX
}

/// Returns `true` if `addr` is a canonical user address strictly below `X86_64_LAYOUT.guest_max_addr`
/// (i.e. outside the upper Rule H2 `stub_reserved` hole).
#[inline]
pub const fn is_guest_user_addr(addr: u64) -> bool {
    is_canonical_user_addr(addr) && addr < X86_64_LAYOUT.guest_max_addr
}

/// Window inside `low_reserved` where stub backends may place the syscall-site
/// patching (`usertrap`) jump table.
///
/// A patched 7-byte `mov $nr, %eax; syscall` site becomes `jmp *abs32`
/// (`ff 24 25 <disp32>`), so the table must sit below 2 GiB and above the
/// host's default `vm.mmap_min_addr` (`0x1_0000`). Bits 16..24 of every
/// address in the window are `0x06`, an invalid opcode in 64-bit mode, so a
/// guest jump to the old `syscall` offset of a patched site raises `#UD`
/// instead of running a stray instruction (gVisor's `usertrap` uses the same window).
pub const USERTRAP_TABLE: AddressRange =
    AddressRange::new(0x0000_0000_0006_0000, 0x0000_0000_0007_0000);

const _: () = {
    assert!(USERTRAP_TABLE.start >= 0x1_0000);
    assert!(USERTRAP_TABLE.start >> 16 == 0x06 && (USERTRAP_TABLE.end - 1) >> 16 == 0x06);
    assert!(USERTRAP_TABLE.end <= X86_64_LAYOUT.low_reserved.end);
};

/// Rule H2 guest address-space layout for x86-64.
///
/// Mirrors the arm64 guest address-space layout from `0x7_0000` up to
/// `0x0000_7f00_0000_0000` (127 TiB), with `stub_reserved` bounded at the
/// 47-bit canonical user VA ceiling `0x0000_8000_0000_0000`:
/// - `[0x0, 0x7_0000)`: 448 KiB low hole: null guard plus [`USERTRAP_TABLE`].
/// - `[0x7_0000, 0x7eff_ffff_0000)`: guest-mappable user region.
/// - `[0x7eff_ffff_0000, 0x7f00_0000_0000)`: 64 KiB fixed vDSO / signal-return trampoline hole,
///   with the read+exec trampoline page fixed at `0x7eff_ffff_0000`.
/// - `[0x7f00_0000_0000, 0x0000_8000_0000_0000)`: 1 TiB upper stub-reserved hole below the
///   47-bit canonical user VA ceiling.
pub const X86_64_LAYOUT: AddressSpaceLayout = AddressSpaceLayout {
    page_size: PAGE_SIZE,
    low_reserved: AddressRange::new(0x0000_0000_0000_0000, 0x0000_0000_0007_0000),
    user_mappable: AddressRange::new(0x0000_0000_0007_0000, 0x0000_7EFF_FFFF_0000),
    vdso_reserved: AddressRange::new(0x0000_7EFF_FFFF_0000, 0x0000_7F00_0000_0000),
    sigreturn_trampoline_page: 0x0000_7EFF_FFFF_0000,
    sigreturn_trampoline_addr: 0x0000_7EFF_FFFF_0000,
    stub_reserved: AddressRange::new(0x0000_7F00_0000_0000, CANONICAL_USER_MAX),
    guest_max_addr: 0x0000_7F00_0000_0000,
    default_stack_top: 0x0000_7EFF_FF00_0000,
    default_mmap_top: 0x0000_7EFE_0000_0000,
    default_pie_base: 0x0000_5555_5555_0000,
};

/// Zero-sized marker type implementing [`Arch`] for Linux x86-64 (`amd64`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct X86_64;

impl Arch for X86_64 {
    const KIND: ArchKind = ArchKind::X86_64;
    const ELF_MACHINE: u16 = EM_X86_64;
    const PAGE_SIZE: u64 = PAGE_SIZE;
    const SYSCALL_INSN_LEN: u64 = SYSCALL_INSN_LEN;
    const LAYOUT: AddressSpaceLayout = X86_64_LAYOUT;
    const PLATFORM_NAME: &'static str = PLATFORM_NAME;
    const SIGRETURN_TRAMPOLINE: &'static [u8] = SIGRETURN_TRAMPOLINE;
    const RED_ZONE_SIZE: u64 = RED_ZONE_SIZE;
    const DEFAULT_FP_LAYOUT: FpStateLayout = FXSAVE_FP_LAYOUT;

    type Regs = Regs;
    type FpState = FpState;
    type CpuFeatures = CpuFeatures;

    fn init_user_regs(entry: u64, sp: u64) -> Self::Regs {
        UserRegs {
            rip: entry,
            rsp: sp,
            cs: USER_CS,
            ss: USER_DS,
            eflags: eflags::DEFAULT_USER_EFLAGS,
            orig_rax: u64::MAX,
            ..UserRegs::default()
        }
    }

    fn syscall_nr(regs: &Self::Regs) -> u64 {
        regs.orig_rax
    }

    fn syscall_args(regs: &Self::Regs) -> [u64; 6] {
        [regs.rdi, regs.rsi, regs.rdx, regs.r10, regs.r8, regs.r9]
    }

    fn syscall_ret(regs: &Self::Regs) -> u64 {
        regs.rax
    }

    fn set_syscall_ret(regs: &mut Self::Regs, value: u64) {
        regs.rax = value;
    }

    fn ip(regs: &Self::Regs) -> u64 {
        regs.rip
    }

    fn set_ip(regs: &mut Self::Regs, value: u64) {
        regs.rip = value;
    }

    fn sp(regs: &Self::Regs) -> u64 {
        regs.rsp
    }

    fn set_sp(regs: &mut Self::Regs, value: u64) {
        regs.rsp = value;
    }

    fn tls(regs: &Self::Regs) -> u64 {
        regs.fs_base
    }

    fn set_tls(regs: &mut Self::Regs, value: u64) {
        regs.fs_base = value;
        regs.fs = 0;
    }

    fn save_syscall_restart_state(_regs: &mut Self::Regs) {
        // No-op on x86-64: `Platform::run` returning `Exit::Syscall` guarantees
        // `orig_rax` already holds the syscall number (natively under Linux
        // `PTRACE_SYSEMU`, which overwrites `rax = -ENOSYS`, and via
        // `UserRegs::save_orig_rax()` in KVM / seccomp-trap backends).
    }

    fn prepare_syscall_restart(regs: &mut Self::Regs) {
        regs.prepare_syscall_restart();
    }

    fn prepare_restart_syscall_block(regs: &mut Self::Regs) {
        regs.prepare_restart_syscall_block();
    }
}
