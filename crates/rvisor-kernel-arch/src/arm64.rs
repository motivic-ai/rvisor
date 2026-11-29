//! arm64 (`aarch64`) Linux architecture definitions.
//!
//! Step 0 defines the contract types (`Regs`, `GeneralRegs`, `FpState`,
//! `UserPtRegs`, verified Linux arm64 syscall numbers, and the Rule H2
//! [`ARM64_LAYOUT`]). Package A1 builds out signal-frame construction/parsing
//! with FP records, ELF/auxv stack setup, and the signal-return trampoline bytes.

use crate::layout::{AddressRange, AddressSpaceLayout};
use crate::{Arch, ArchKind, FpStateLayout};
use rvisor_kernel_abi::elf::EM_AARCH64;

/// Guest page size on arm64 (4 KiB).
pub const PAGE_SIZE: u64 = 4096;

/// Width in bytes of an AArch64 `svc #0` instruction.
pub const SYSCALL_INSN_LEN: u64 = 4;

/// `AT_PLATFORM` string on Linux arm64.
pub const PLATFORM_NAME: &str = "aarch64";

/// AArch64 has no ABI red zone below `sp`.
pub const RED_ZONE_SIZE: u64 = 0;

/// Machine code bytes mapped at `ARM64_LAYOUT.sigreturn_trampoline_addr`:
/// `mov x8, #139` (`0xd2801168`); `svc #0` (`0xd4000001`).
pub const SIGRETURN_TRAMPOLINE: &[u8] = &[0x68, 0x11, 0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4];

/// Feature mask bit indicating standard 528-byte AArch64 FPSIMD/NEON state.
pub const FP_FEATURE_FPSIMD: u64 = 1 << 0;

/// Default arm64 FP/SIMD buffer layout (`struct user_fpsimd_state`: 528 bytes, 16-byte aligned).
pub const DEFAULT_FP_LAYOUT: FpStateLayout = FpStateLayout {
    size: 528,
    align: 16,
    feature_mask: FP_FEATURE_FPSIMD,
};

/// Guest-observable arm64 CPU feature descriptor recorded in scheduling shape classes and snapshots.
///
/// Zero implicit padding bytes (72 bytes total) for deterministic snapshot hashing.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct CpuFeatures {
    pub hwcap: u64,
    pub hwcap2: u64,
    pub id_aa64isar0: u64,
    pub id_aa64isar1: u64,
    pub id_aa64pfr0: u64,
    pub id_aa64pfr1: u64,
    pub id_aa64mmfr0: u64,
    pub id_aa64mmfr1: u64,
    /// `DCZID_EL0` data-cache zero block size descriptor.
    pub dczid_el0: u32,
    /// `CTR_EL0` cache-type register (I/D cache line sizes).
    pub ctr_el0: u32,
}

impl CpuFeatures {
    /// Returns `true` if a host exposing `self` can safely run or restore a guest
    /// expecting `baseline` feature bits and matching cache-line geometry (when non-zero).
    pub const fn is_superset_of(&self, baseline: &Self) -> bool {
        (self.hwcap & baseline.hwcap) == baseline.hwcap
            && (self.hwcap2 & baseline.hwcap2) == baseline.hwcap2
            && (baseline.dczid_el0 == 0 || self.dczid_el0 == baseline.dczid_el0)
            && (baseline.ctr_el0 == 0 || self.ctr_el0 == baseline.ctr_el0)
    }
}

/// AArch64 `PSTATE` / `SPSR_EL1` mode and interrupt mask bits.
pub mod pstate {
    pub const MODE_EL0T: u64 = 0x0000_0000;
    pub const MODE_MASK: u64 = 0x0000_000F;
    pub const MODE32_BIT: u64 = 0x0000_0010;
    pub const F_BIT: u64 = 0x0000_0040;
    pub const I_BIT: u64 = 0x0000_0080;
    pub const A_BIT: u64 = 0x0000_0100;
    pub const D_BIT: u64 = 0x0000_0200;
    /// Speculative Store Bypass Safe (ARMv8.5-A+, live in EL0t PSTATE on Apple Silicon / Neoverse).
    pub const SSBS_BIT: u64 = 0x0000_1000;
    /// Software Step bit (MDSCR/PSTATE.SS, bit 21).
    pub const SS_BIT: u64 = 0x0020_0000;
    pub const NZCV_MASK: u64 = 0xF000_0000;
    /// Architectural RES0 bits in `SPSR_EL1` for AArch64 user mode.
    pub const RES0_MASK: u64 = 0xFFFF_FFFF_0CDF_E020;
}

/// Linux `NT_*` ptrace regset identifiers on arm64 (`uapi/linux/elf.h`).
pub mod regset {
    pub const NT_PRSTATUS: usize = 1;
    pub const NT_PRFPREG: usize = 2;
    pub const NT_ARM_TLS: usize = 0x401;
}

/// Rule H2 guest address-space layout for arm64.
///
/// The guest ceiling sits at `0x0000_7f00_0000_0000` (127 TiB), leaving:
/// - `[0x0, 0x1_0000)`: 64 KiB low null-guard hole (satisfies `vm.mmap_min_addr`).
/// - `[0x1_0000, 0x7eff_ffff_0000)`: guest-mappable user region.
/// - `[0x7eff_ffff_0000, 0x7f00_0000_0000)`: 64 KiB fixed vDSO / signal-return trampoline hole,
///   with the read+exec trampoline page fixed at `0x7eff_ffff_0000`.
/// - `[0x7f00_0000_0000, 0x1_0000_0000_0000)`: upper stub-reserved hole for ptrace/seccomp-trap
///   stub code, data, and stacks (stays well below 48-bit VA `TASK_SIZE` and also fits 47-bit
///   x86-64 ceilings cleanly).
pub const ARM64_LAYOUT: AddressSpaceLayout = AddressSpaceLayout {
    page_size: PAGE_SIZE,
    low_reserved: AddressRange::new(0x0000_0000_0000_0000, 0x0000_0000_0001_0000),
    user_mappable: AddressRange::new(0x0000_0000_0001_0000, 0x0000_7EFF_FFFF_0000),
    vdso_reserved: AddressRange::new(0x0000_7EFF_FFFF_0000, 0x0000_7F00_0000_0000),
    sigreturn_trampoline_page: 0x0000_7EFF_FFFF_0000,
    sigreturn_trampoline_addr: 0x0000_7EFF_FFFF_0000,
    stub_reserved: AddressRange::new(0x0000_7F00_0000_0000, 0x0001_0000_0000_0000),
    guest_max_addr: 0x0000_7F00_0000_0000,
    default_stack_top: 0x0000_7EFF_FF00_0000,
    default_mmap_top: 0x0000_7EFE_0000_0000,
    default_pie_base: 0x0000_5555_5555_0000,
};

/// Exact Linux `struct user_pt_regs` layout transferred by `PTRACE_GETREGSET(NT_PRSTATUS)` (272 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct UserPtRegs {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub pstate: u64,
}

/// arm64 general-purpose registers plus EL0 thread pointer (`TPIDR_EL0`) and saved `orig_x0`.
///
/// Passed across `Platform::run` (288 bytes, zero implicit padding). Floating-point /
/// NEON state ([`FpState`]) is stored separately in its own buffer/column rather than
/// copied by value on every trap.
///
/// On arm64 the thread pointer is a user-writable system register carried as
/// per-task state (`NT_ARM_TLS` under ptrace). `orig_x0` preserves the first
/// syscall argument across syscall return / restart.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct Regs {
    pub pt: UserPtRegs,
    pub tpidr_el0: u64,
    pub orig_x0: u64,
}

/// Alias for [`Regs`] kept for readability alongside [`UserPtRegs`].
pub type GeneralRegs = Regs;

/// arm64 floating-point / NEON SIMD register container (`struct user_fpsimd_state`, 528 bytes).
///
/// Matches the exact layout transferred by `PTRACE_GETREGSET(NT_PRFPREG)` and
/// carried inside `struct fpsimd_context` of an arm64 signal frame. Stored
/// separately from [`Regs`]. Explicit `_reserved` zero fields eliminate
/// implicit struct padding.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C, align(16))]
pub struct FpState {
    /// 32 × 128-bit SIMD/FP registers (`v0..=v31`) stored as `[low64, high64]`.
    pub vregs: [[u64; 2]; 32],
    /// Floating-point status register (`FPSR`).
    pub fpsr: u32,
    /// Floating-point control register (`FPCR`).
    pub fpcr: u32,
    /// Explicit alignment tail (must stay zero for deterministic hashing).
    pub _reserved: [u32; 2],
}

impl Regs {
    /// Snapshot `x0` into `orig_x0` upon syscall entry for potential restart.
    pub fn save_orig_x0(&mut self) {
        self.orig_x0 = self.pt.x[0];
    }

    /// Rewind `pc` by one `svc #0` instruction and restore `x0` from `orig_x0`.
    pub fn prepare_syscall_restart(&mut self) {
        self.pt.pc = self.pt.pc.wrapping_sub(SYSCALL_INSN_LEN);
        self.pt.x[0] = self.orig_x0;
    }

    /// Rewind `pc` and redirect `x8` to `SYS_RESTART_SYSCALL` (128).
    pub fn prepare_restart_syscall_block(&mut self) {
        self.prepare_syscall_restart();
        self.pt.x[8] = syscall::SYS_RESTART_SYSCALL;
    }
}

/// Zero-sized marker type implementing [`Arch`] for arm64 (`aarch64`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Arm64;

impl Arch for Arm64 {
    const KIND: ArchKind = ArchKind::Arm64;
    const ELF_MACHINE: u16 = EM_AARCH64;
    const PAGE_SIZE: u64 = PAGE_SIZE;
    const SYSCALL_INSN_LEN: u64 = SYSCALL_INSN_LEN;
    const LAYOUT: AddressSpaceLayout = ARM64_LAYOUT;
    const PLATFORM_NAME: &'static str = PLATFORM_NAME;
    const SIGRETURN_TRAMPOLINE: &'static [u8] = SIGRETURN_TRAMPOLINE;
    const RED_ZONE_SIZE: u64 = RED_ZONE_SIZE;
    const DEFAULT_FP_LAYOUT: FpStateLayout = DEFAULT_FP_LAYOUT;

    type Regs = Regs;
    type FpState = FpState;
    type CpuFeatures = CpuFeatures;

    fn init_user_regs(entry: u64, sp: u64) -> Self::Regs {
        let mut regs = Regs::default();
        regs.pt.pc = entry;
        regs.pt.sp = sp;
        regs.pt.pstate = pstate::MODE_EL0T;
        regs
    }

    fn init_fp_state() -> Self::FpState {
        FpState::default()
    }

    fn syscall_nr(regs: &Self::Regs) -> u64 {
        regs.pt.x[8]
    }

    fn syscall_args(regs: &Self::Regs) -> [u64; 6] {
        [
            regs.pt.x[0],
            regs.pt.x[1],
            regs.pt.x[2],
            regs.pt.x[3],
            regs.pt.x[4],
            regs.pt.x[5],
        ]
    }

    fn syscall_ret(regs: &Self::Regs) -> u64 {
        regs.pt.x[0]
    }

    fn set_syscall_ret(regs: &mut Self::Regs, value: u64) {
        regs.pt.x[0] = value;
    }

    fn ip(regs: &Self::Regs) -> u64 {
        regs.pt.pc
    }

    fn set_ip(regs: &mut Self::Regs, value: u64) {
        regs.pt.pc = value;
    }

    fn sp(regs: &Self::Regs) -> u64 {
        regs.pt.sp
    }

    fn set_sp(regs: &mut Self::Regs, value: u64) {
        regs.pt.sp = value;
    }

    fn tls(regs: &Self::Regs) -> u64 {
        regs.tpidr_el0
    }

    fn set_tls(regs: &mut Self::Regs, value: u64) {
        regs.tpidr_el0 = value;
    }

    fn save_syscall_restart_state(regs: &mut Self::Regs) {
        regs.save_orig_x0();
    }

    fn prepare_syscall_restart(regs: &mut Self::Regs) {
        regs.prepare_syscall_restart();
    }

    fn prepare_restart_syscall_block(regs: &mut Self::Regs) {
        regs.prepare_restart_syscall_block();
    }
}

/// Linux arm64 (`uapi/asm-generic/unistd.h`) syscall numbers.
///
/// arm64 intentionally omits x86-64 legacy syscalls (`open`, `dup2`, `pipe`,
/// `fork`, `arch_prctl`); binaries use `openat`, `dup3`, `pipe2`, `clone`, and
/// direct `TPIDR_EL0` access.
pub mod syscall {
    pub const SYS_GETCWD: u64 = 17;
    pub const SYS_EVENTFD2: u64 = 19;
    pub const SYS_EPOLL_CREATE1: u64 = 20;
    pub const SYS_EPOLL_CTL: u64 = 21;
    pub const SYS_EPOLL_PWAIT: u64 = 22;
    pub const SYS_DUP: u64 = 23;
    pub const SYS_DUP3: u64 = 24;
    pub const SYS_FCNTL: u64 = 25;
    pub const SYS_IOCTL: u64 = 29;
    pub const SYS_MKDIRAT: u64 = 34;
    pub const SYS_UNLINKAT: u64 = 35;
    pub const SYS_RENAMEAT: u64 = 38;
    pub const SYS_FACCESSAT: u64 = 48;
    pub const SYS_CHDIR: u64 = 49;
    pub const SYS_OPENAT: u64 = 56;
    pub const SYS_CLOSE: u64 = 57;
    pub const SYS_PIPE2: u64 = 59;
    pub const SYS_GETDENTS64: u64 = 61;
    pub const SYS_LSEEK: u64 = 62;
    pub const SYS_READ: u64 = 63;
    pub const SYS_WRITE: u64 = 64;
    pub const SYS_READV: u64 = 65;
    pub const SYS_WRITEV: u64 = 66;
    pub const SYS_PSELECT6: u64 = 72;
    pub const SYS_PPOLL: u64 = 73;
    pub const SYS_READLINKAT: u64 = 78;
    pub const SYS_NEWFSTATAT: u64 = 79;
    pub const SYS_FSTAT: u64 = 80;
    pub const SYS_EXIT: u64 = 93;
    pub const SYS_EXIT_GROUP: u64 = 94;
    pub const SYS_SET_TID_ADDRESS: u64 = 96;
    pub const SYS_FUTEX: u64 = 98;
    pub const SYS_SET_ROBUST_LIST: u64 = 99;
    pub const SYS_NANOSLEEP: u64 = 101;
    pub const SYS_CLOCK_GETTIME: u64 = 113;
    pub const SYS_CLOCK_GETRES: u64 = 114;
    pub const SYS_CLOCK_NANOSLEEP: u64 = 115;
    pub const SYS_SCHED_YIELD: u64 = 124;
    pub const SYS_RESTART_SYSCALL: u64 = 128;
    pub const SYS_KILL: u64 = 129;
    pub const SYS_TKILL: u64 = 130;
    pub const SYS_TGKILL: u64 = 131;
    pub const SYS_SIGALTSTACK: u64 = 132;
    pub const SYS_RT_SIGSUSPEND: u64 = 133;
    pub const SYS_RT_SIGACTION: u64 = 134;
    pub const SYS_RT_SIGPROCMASK: u64 = 135;
    pub const SYS_RT_SIGPENDING: u64 = 136;
    pub const SYS_RT_SIGTIMEDWAIT: u64 = 137;
    pub const SYS_RT_SIGRETURN: u64 = 139;
    pub const SYS_UNAME: u64 = 160;
    pub const SYS_PRCTL: u64 = 167;
    pub const SYS_GETPID: u64 = 172;
    pub const SYS_GETPPID: u64 = 173;
    pub const SYS_GETUID: u64 = 174;
    pub const SYS_GETEUID: u64 = 175;
    pub const SYS_GETGID: u64 = 176;
    pub const SYS_GETEGID: u64 = 177;
    pub const SYS_GETTID: u64 = 178;
    pub const SYS_BRK: u64 = 214;
    pub const SYS_MUNMAP: u64 = 215;
    pub const SYS_MREMAP: u64 = 216;
    pub const SYS_CLONE: u64 = 220;
    pub const SYS_EXECVE: u64 = 221;
    pub const SYS_MMAP: u64 = 222;
    pub const SYS_MPROTECT: u64 = 226;
    pub const SYS_MADVISE: u64 = 233;
    pub const SYS_WAIT4: u64 = 260;
    pub const SYS_PRLIMIT64: u64 = 261;
    pub const SYS_GETRANDOM: u64 = 278;
    pub const SYS_RSEQ: u64 = 293;
    pub const SYS_CLONE3: u64 = 435;
}
