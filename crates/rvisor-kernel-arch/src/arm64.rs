//! arm64 (`aarch64`) Linux architecture definitions.
//!
//! Defines the arm64 register containers (`Regs`, `GeneralRegs`, `FpState`,
//! `UserPtRegs`), `CpuFeatures`, verified Linux arm64 syscall numbers, the Rule H2
//! [`ARM64_LAYOUT`], the fixed signal-return trampoline (`trampoline`), and
//! Linux 6.12 `rt_sigframe` build/parse helpers (`signal`).

use crate::layout::{AddressRange, AddressSpaceLayout};
use crate::{Arch, ArchKind, FpStateLayout};
use rvisor_kernel_abi::elf::EM_AARCH64;

pub mod signal;
pub mod trampoline;

pub use signal::{
    FPSIMD_CONTEXT_SIZE, FPSIMD_MAGIC, RT_SIGFRAME_ALIGN, RT_SIGFRAME_INFO_OFFSET,
    RT_SIGFRAME_SIZE, RT_SIGFRAME_UC_OFFSET, SIGCONTEXT_SIZE, SIGINFO_SIZE, UC_MCONTEXT_OFFSET,
    UCONTEXT_SIZE, build_rt_sigframe, build_rt_sigframe_into, parse_rt_sigframe,
    parse_rt_sigframe_at, parse_ucontext, restore_rt_sigframe, sanitize_user_pstate,
    validate_frame_addr, validate_user_pstate,
};
pub use trampoline::{
    MOV_X8_RT_SIGRETURN_INSN, SIGRETURN_TRAMPOLINE_BYTES, SIGRETURN_TRAMPOLINE_INSNS,
    SIGRETURN_TRAMPOLINE_LEN, SIGRETURN_TRAMPOLINE_OFFSET, SVC_0_INSN, sigreturn_trampoline_page,
};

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
pub const SIGRETURN_TRAMPOLINE: &[u8] = &trampoline::SIGRETURN_TRAMPOLINE_BYTES;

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
    /// Compare 16 4-bit unsigned ARMv8 ID register fields (`self_nib >= base_nib`).
    ///
    /// A zero `baseline` register imposes no constraint (permissive default for
    /// unpopulated feature descriptors).
    const fn unsigned_id_reg_superset(host: u64, baseline: u64) -> bool {
        if baseline == 0 {
            return true;
        }
        let mut shift = 0u32;
        while shift < 64 {
            let h = (host >> shift) & 0xF;
            let b = (baseline >> shift) & 0xF;
            if h < b {
                return false;
            }
            shift += 4;
        }
        true
    }

    /// Compare `ID_AA64PFR0_EL1` 4-bit fields, handling signed fields `FP` (`[19:16]`)
    /// and `AdvSIMD` (`[23:20]`) where `0xF` (`-1`) means absent while `0x0..=0x7`
    /// encode ascending implemented versions (`0xF < 0x0 < 0x1 < ...`).
    const fn pfr0_superset(host: u64, baseline: u64) -> bool {
        if baseline == 0 {
            return true;
        }
        let mut shift = 0u32;
        while shift < 64 {
            let h = ((host >> shift) & 0xF) as u8;
            let b = ((baseline >> shift) & 0xF) as u8;
            if shift == 16 || shift == 20 {
                // Signed 4-bit nibble: sign-extend 4-bit two's complement to i8 (`0xF => -1`).
                let hs = ((h << 4) as i8) >> 4;
                let bs = ((b << 4) as i8) >> 4;
                if hs < bs {
                    return false;
                }
            } else if h < b {
                return false;
            }
            shift += 4;
        }
        true
    }

    /// Returns `true` if a host exposing `self` can safely run or restore a guest
    /// expecting `baseline` feature bits, `ID_AA64*` nibble capabilities, and matching
    /// cache-line geometry (when non-zero).
    pub const fn is_superset_of(&self, baseline: &Self) -> bool {
        (self.hwcap & baseline.hwcap) == baseline.hwcap
            && (self.hwcap2 & baseline.hwcap2) == baseline.hwcap2
            && Self::unsigned_id_reg_superset(self.id_aa64isar0, baseline.id_aa64isar0)
            && Self::unsigned_id_reg_superset(self.id_aa64isar1, baseline.id_aa64isar1)
            && Self::pfr0_superset(self.id_aa64pfr0, baseline.id_aa64pfr0)
            && Self::unsigned_id_reg_superset(self.id_aa64pfr1, baseline.id_aa64pfr1)
            && Self::unsigned_id_reg_superset(self.id_aa64mmfr0, baseline.id_aa64mmfr0)
            && Self::unsigned_id_reg_superset(self.id_aa64mmfr1, baseline.id_aa64mmfr1)
            && (baseline.dczid_el0 == 0 || self.dczid_el0 == baseline.dczid_el0)
            && (baseline.ctr_el0 == 0 || self.ctr_el0 == baseline.ctr_el0)
    }

    /// What a guest booted on a host described by `self` is shown, and what a restore host must
    /// offer (`host.is_superset_of(&view)`): the [`hwcap::GUEST`] / [`hwcap2::GUEST`] subset of
    /// the host's bits, and the `DCZID_EL0` / `CTR_EL0` values the guest reads directly and
    /// caches. ID registers stay 0 (no constraint): the guest is not told it may read them
    /// (`HWCAP_CPUID` is hidden). Computed once at boot; a restored sandbox keeps, shows and
    /// records again the view it was booted with, never one recomputed on the new host.
    pub const fn guest_view(&self) -> Self {
        Self {
            hwcap: self.hwcap & hwcap::GUEST,
            hwcap2: self.hwcap2 & hwcap2::GUEST,
            id_aa64isar0: 0,
            id_aa64isar1: 0,
            id_aa64pfr0: 0,
            id_aa64pfr1: 0,
            id_aa64mmfr0: 0,
            id_aa64mmfr1: 0,
            dczid_el0: self.dczid_el0,
            ctr_el0: self.ctr_el0,
        }
    }
}

/// Linux arm64 `AT_HWCAP` bits (`uapi/asm/hwcap.h`) and the subset a guest is shown.
pub mod hwcap {
    pub const FP: u64 = 1 << 0;
    pub const ASIMD: u64 = 1 << 1;
    pub const EVTSTRM: u64 = 1 << 2;
    pub const AES: u64 = 1 << 3;
    pub const PMULL: u64 = 1 << 4;
    pub const SHA1: u64 = 1 << 5;
    pub const SHA2: u64 = 1 << 6;
    pub const CRC32: u64 = 1 << 7;
    pub const ATOMICS: u64 = 1 << 8;
    pub const FPHP: u64 = 1 << 9;
    pub const ASIMDHP: u64 = 1 << 10;
    pub const CPUID: u64 = 1 << 11;
    pub const ASIMDRDM: u64 = 1 << 12;
    pub const JSCVT: u64 = 1 << 13;
    pub const FCMA: u64 = 1 << 14;
    pub const LRCPC: u64 = 1 << 15;
    pub const DCPOP: u64 = 1 << 16;
    pub const SHA3: u64 = 1 << 17;
    pub const SM3: u64 = 1 << 18;
    pub const SM4: u64 = 1 << 19;
    pub const ASIMDDP: u64 = 1 << 20;
    pub const SHA512: u64 = 1 << 21;
    pub const SVE: u64 = 1 << 22;
    pub const ASIMDFHM: u64 = 1 << 23;
    pub const DIT: u64 = 1 << 24;
    pub const USCAT: u64 = 1 << 25;
    pub const ILRCPC: u64 = 1 << 26;
    pub const FLAGM: u64 = 1 << 27;
    pub const SSBS: u64 = 1 << 28;
    pub const SB: u64 = 1 << 29;
    pub const PACA: u64 = 1 << 30;
    pub const PACG: u64 = 1 << 31;

    /// Bits a guest may be shown (an allowlist; every bit not listed is hidden): instructions
    /// whose only state is the general registers, NZCV/`PSTATE` and FPSIMD, which every backend
    /// and the signal frame carry; the same set gVisor gives. Hidden on purpose: `SVE` (Z/P/FFR
    /// and the vector length are not carried), `PACA` (the platform turns the guest's address
    /// keys off), `PACG` (the generic key cannot be turned off and is per process), `CPUID` (ID
    /// registers read from EL0 are the host's), `SSBS` and `SB` (no software needs them).
    pub const GUEST: u64 = FP
        | ASIMD
        | EVTSTRM
        | AES
        | PMULL
        | SHA1
        | SHA2
        | CRC32
        | ATOMICS
        | FPHP
        | ASIMDHP
        | ASIMDRDM
        | JSCVT
        | FCMA
        | LRCPC
        | DCPOP
        | SHA3
        | SM3
        | SM4
        | ASIMDDP
        | SHA512
        | ASIMDFHM
        | DIT
        | USCAT
        | ILRCPC
        | FLAGM;
}

/// Linux arm64 `AT_HWCAP2` bits (`uapi/asm/hwcap.h`) and the subset a guest is shown.
pub mod hwcap2 {
    pub const DCPODP: u64 = 1 << 0;
    pub const SVE2: u64 = 1 << 1;
    pub const FLAGM2: u64 = 1 << 7;
    pub const FRINT: u64 = 1 << 8;
    pub const I8MM: u64 = 1 << 13;
    pub const BF16: u64 = 1 << 14;
    pub const DGH: u64 = 1 << 15;
    pub const RNG: u64 = 1 << 16;
    pub const BTI: u64 = 1 << 17;
    pub const MTE: u64 = 1 << 18;
    pub const SME: u64 = 1 << 23;
    pub const MOPS: u64 = 1 << 43;

    /// Bits a guest may be shown (an allowlist; every bit not listed is hidden). Hidden on
    /// purpose: every SVE and SME bit, `BTI` (guest `PROT_BTI` is refused), `MTE` (tags are not
    /// carried and `PROT_MTE` is refused), `MOPS` and `RNG` (on no target host; revisit then).
    pub const GUEST: u64 = DCPODP | FLAGM2 | FRINT | I8MM | BF16 | DGH;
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
    pub const DAIF_MASK: u64 = F_BIT | I_BIT | A_BIT | D_BIT;
    /// Speculative Store Bypass Safe (`SSBS`, ARMv8.5-A+) user-accessible flag.
    pub const SSBS_BIT: u64 = 0x0000_1000;
    /// Privileged Software Step (`DBG_SPSR_SS`, bit 21); must not be forged by EL0.
    pub const SS_BIT: u64 = 0x0020_0000;
    pub const NZCV_MASK: u64 = 0xF000_0000;
    /// Architectural RES0 bits in `SPSR_EL1` for AArch64 user mode.
    pub const RES0_MASK: u64 = 0xFFFF_FFFF_0CDF_E020;
    /// Bits forbidden in EL0t AArch64 user-mode `PSTATE` during `rt_sigreturn`.
    pub const FORBIDDEN_MASK: u64 = MODE_MASK | MODE32_BIT | DAIF_MASK | SS_BIT | RES0_MASK;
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
/// NEON state ([`FpState`]) is stored separately and transferred via
/// `Platform::get_fp_state` / `Platform::set_fp_state` rather than copied on every trap.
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

impl FpState {
    /// Exact byte size of `struct user_fpsimd_state` (528 bytes).
    pub const SIZE: usize = 528;

    /// Serialize into its exact 528-byte little-endian `user_fpsimd_state` image.
    pub fn to_le_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        for (i, vreg) in self.vregs.iter().enumerate() {
            let off = i * 16;
            out[off..off + 8].copy_from_slice(&vreg[0].to_le_bytes());
            out[off + 8..off + 16].copy_from_slice(&vreg[1].to_le_bytes());
        }
        out[512..516].copy_from_slice(&self.fpsr.to_le_bytes());
        out[516..520].copy_from_slice(&self.fpcr.to_le_bytes());
        out[520..524].copy_from_slice(&self._reserved[0].to_le_bytes());
        out[524..528].copy_from_slice(&self._reserved[1].to_le_bytes());
        out
    }

    /// Deserialize from its exact 528-byte little-endian `user_fpsimd_state` image.
    pub fn from_le_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        let mut vregs = [[0u64; 2]; 32];
        for (i, slot) in vregs.iter_mut().enumerate() {
            let off = i * 16;
            slot[0] = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
            slot[1] = u64::from_le_bytes(bytes[off + 8..off + 16].try_into().unwrap());
        }
        let fpsr = u32::from_le_bytes(bytes[512..516].try_into().unwrap());
        let fpcr = u32::from_le_bytes(bytes[516..520].try_into().unwrap());
        Self {
            vregs,
            fpsr,
            fpcr,
            _reserved: [0; 2],
        }
    }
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
    const PLATFORM_NAME: &'static str = PLATFORM_NAME;
    const ELF_MACHINE: u16 = EM_AARCH64;
    const PAGE_SIZE: u64 = PAGE_SIZE;
    const SYSCALL_INSN_LEN: u64 = SYSCALL_INSN_LEN;
    const RED_ZONE_SIZE: u64 = RED_ZONE_SIZE;
    const SIGRETURN_TRAMPOLINE: &'static [u8] = &trampoline::SIGRETURN_TRAMPOLINE_BYTES;
    const LAYOUT: AddressSpaceLayout = ARM64_LAYOUT;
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

    fn save_syscall_restart_state(regs: &mut Self::Regs) {
        regs.save_orig_x0();
    }

    fn prepare_syscall_restart(regs: &mut Self::Regs) {
        regs.prepare_syscall_restart();
    }

    fn prepare_restart_syscall_block(regs: &mut Self::Regs) {
        regs.prepare_restart_syscall_block();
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
}

/// Linux arm64 (`uapi/asm-generic/unistd.h`) syscall numbers.
///
/// arm64 intentionally omits x86-64 legacy syscalls (`open`, `dup2`, `pipe`,
/// `fork`, `arch_prctl`); binaries use `openat`, `dup3`, `pipe2`, `clone`, and
/// direct `TPIDR_EL0` access.
pub mod syscall {
    pub const SYS_SETXATTR: u64 = 5;
    pub const SYS_LSETXATTR: u64 = 6;
    pub const SYS_FSETXATTR: u64 = 7;
    pub const SYS_GETXATTR: u64 = 8;
    pub const SYS_LGETXATTR: u64 = 9;
    pub const SYS_FGETXATTR: u64 = 10;
    pub const SYS_LISTXATTR: u64 = 11;
    pub const SYS_LLISTXATTR: u64 = 12;
    pub const SYS_FLISTXATTR: u64 = 13;
    pub const SYS_REMOVEXATTR: u64 = 14;
    pub const SYS_LREMOVEXATTR: u64 = 15;
    pub const SYS_FREMOVEXATTR: u64 = 16;
    pub const SYS_GETCWD: u64 = 17;
    pub const SYS_EVENTFD2: u64 = 19;
    pub const SYS_EPOLL_CREATE1: u64 = 20;
    pub const SYS_EPOLL_CTL: u64 = 21;
    pub const SYS_EPOLL_PWAIT: u64 = 22;
    pub const SYS_DUP: u64 = 23;
    pub const SYS_DUP3: u64 = 24;
    pub const SYS_FCNTL: u64 = 25;
    pub const SYS_IOCTL: u64 = 29;
    pub const SYS_FLOCK: u64 = 32;
    pub const SYS_MKNODAT: u64 = 33;
    pub const SYS_MKDIRAT: u64 = 34;
    pub const SYS_UNLINKAT: u64 = 35;
    pub const SYS_SYMLINKAT: u64 = 36;
    pub const SYS_LINKAT: u64 = 37;
    pub const SYS_RENAMEAT: u64 = 38;
    pub const SYS_STATFS: u64 = 43;
    pub const SYS_FSTATFS: u64 = 44;
    pub const SYS_TRUNCATE: u64 = 45;
    pub const SYS_FTRUNCATE: u64 = 46;
    pub const SYS_FACCESSAT: u64 = 48;
    pub const SYS_CHDIR: u64 = 49;
    pub const SYS_FCHDIR: u64 = 50;
    pub const SYS_FCHMOD: u64 = 52;
    pub const SYS_FCHMODAT: u64 = 53;
    pub const SYS_FCHOWNAT: u64 = 54;
    pub const SYS_FCHOWN: u64 = 55;
    pub const SYS_OPENAT: u64 = 56;
    pub const SYS_CLOSE: u64 = 57;
    pub const SYS_PIPE2: u64 = 59;
    pub const SYS_GETDENTS64: u64 = 61;
    pub const SYS_LSEEK: u64 = 62;
    pub const SYS_READ: u64 = 63;
    pub const SYS_WRITE: u64 = 64;
    pub const SYS_READV: u64 = 65;
    pub const SYS_WRITEV: u64 = 66;
    pub const SYS_PREAD64: u64 = 67;
    pub const SYS_PWRITE64: u64 = 68;
    pub const SYS_PREADV: u64 = 69;
    pub const SYS_PWRITEV: u64 = 70;
    pub const SYS_SENDFILE: u64 = 71;
    pub const SYS_PSELECT6: u64 = 72;
    pub const SYS_PPOLL: u64 = 73;
    pub const SYS_SIGNALFD4: u64 = 74;
    pub const SYS_VMSPLICE: u64 = 75;
    pub const SYS_SPLICE: u64 = 76;
    pub const SYS_TEE: u64 = 77;
    pub const SYS_READLINKAT: u64 = 78;
    pub const SYS_NEWFSTATAT: u64 = 79;
    pub const SYS_FSTAT: u64 = 80;
    pub const SYS_FSYNC: u64 = 82;
    pub const SYS_FDATASYNC: u64 = 83;
    pub const SYS_UTIMENSAT: u64 = 88;
    pub const SYS_CAPGET: u64 = 90;
    pub const SYS_CAPSET: u64 = 91;
    pub const SYS_EXIT: u64 = 93;
    pub const SYS_EXIT_GROUP: u64 = 94;
    pub const SYS_WAITID: u64 = 95;
    pub const SYS_SET_TID_ADDRESS: u64 = 96;
    pub const SYS_UNSHARE: u64 = 97;
    pub const SYS_FUTEX: u64 = 98;
    pub const SYS_SET_ROBUST_LIST: u64 = 99;
    pub const SYS_GET_ROBUST_LIST: u64 = 100;
    pub const SYS_NANOSLEEP: u64 = 101;
    pub const SYS_GETITIMER: u64 = 102;
    pub const SYS_SETITIMER: u64 = 103;
    pub const SYS_CLOCK_SETTIME: u64 = 112;
    pub const SYS_CLOCK_GETTIME: u64 = 113;
    pub const SYS_CLOCK_GETRES: u64 = 114;
    pub const SYS_CLOCK_NANOSLEEP: u64 = 115;
    pub const SYS_PTRACE: u64 = 117;
    pub const SYS_SCHED_GETSCHEDULER: u64 = 120;
    pub const SYS_SCHED_GETPARAM: u64 = 121;
    pub const SYS_SCHED_SETAFFINITY: u64 = 122;
    pub const SYS_SCHED_GETAFFINITY: u64 = 123;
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
    pub const SYS_RT_SIGQUEUEINFO: u64 = 138;
    pub const SYS_RT_SIGRETURN: u64 = 139;
    pub const SYS_SETPRIORITY: u64 = 140;
    pub const SYS_GETPRIORITY: u64 = 141;
    pub const SYS_SETGID: u64 = 144;
    pub const SYS_SETUID: u64 = 146;
    pub const SYS_SETRESUID: u64 = 147;
    pub const SYS_GETRESUID: u64 = 148;
    pub const SYS_SETRESGID: u64 = 149;
    pub const SYS_GETRESGID: u64 = 150;
    pub const SYS_TIMES: u64 = 153;
    pub const SYS_SETPGID: u64 = 154;
    pub const SYS_GETPGID: u64 = 155;
    pub const SYS_GETSID: u64 = 156;
    pub const SYS_SETSID: u64 = 157;
    pub const SYS_GETGROUPS: u64 = 158;
    pub const SYS_SETGROUPS: u64 = 159;
    pub const SYS_UNAME: u64 = 160;
    pub const SYS_GETRLIMIT: u64 = 163;
    pub const SYS_SETRLIMIT: u64 = 164;
    pub const SYS_GETRUSAGE: u64 = 165;
    pub const SYS_UMASK: u64 = 166;
    pub const SYS_PRCTL: u64 = 167;
    pub const SYS_GETCPU: u64 = 168;
    pub const SYS_GETTIMEOFDAY: u64 = 169;
    pub const SYS_GETPID: u64 = 172;
    pub const SYS_GETPPID: u64 = 173;
    pub const SYS_GETUID: u64 = 174;
    pub const SYS_GETEUID: u64 = 175;
    pub const SYS_GETGID: u64 = 176;
    pub const SYS_GETEGID: u64 = 177;
    pub const SYS_GETTID: u64 = 178;
    pub const SYS_SYSINFO: u64 = 179;
    pub const SYS_SOCKET: u64 = 198;
    pub const SYS_SOCKETPAIR: u64 = 199;
    pub const SYS_BIND: u64 = 200;
    pub const SYS_LISTEN: u64 = 201;
    pub const SYS_ACCEPT: u64 = 202;
    pub const SYS_CONNECT: u64 = 203;
    pub const SYS_GETSOCKNAME: u64 = 204;
    pub const SYS_GETPEERNAME: u64 = 205;
    pub const SYS_SENDTO: u64 = 206;
    pub const SYS_RECVFROM: u64 = 207;
    pub const SYS_SETSOCKOPT: u64 = 208;
    pub const SYS_GETSOCKOPT: u64 = 209;
    pub const SYS_SHUTDOWN: u64 = 210;
    pub const SYS_SENDMSG: u64 = 211;
    pub const SYS_RECVMSG: u64 = 212;
    pub const SYS_BRK: u64 = 214;
    pub const SYS_MUNMAP: u64 = 215;
    pub const SYS_MREMAP: u64 = 216;
    pub const SYS_CLONE: u64 = 220;
    pub const SYS_EXECVE: u64 = 221;
    pub const SYS_MMAP: u64 = 222;
    pub const SYS_FADVISE64: u64 = 223;
    pub const SYS_MPROTECT: u64 = 226;
    pub const SYS_MSYNC: u64 = 227;
    pub const SYS_MINCORE: u64 = 232;
    pub const SYS_MADVISE: u64 = 233;
    pub const SYS_ACCEPT4: u64 = 242;
    pub const SYS_RECVMMSG: u64 = 243;
    pub const SYS_WAIT4: u64 = 260;
    pub const SYS_PRLIMIT64: u64 = 261;
    pub const SYS_SENDMMSG: u64 = 269;
    pub const SYS_RENAMEAT2: u64 = 276;
    pub const SYS_GETRANDOM: u64 = 278;
    pub const SYS_MEMFD_CREATE: u64 = 279;
    pub const SYS_EXECVEAT: u64 = 281;
    pub const SYS_MEMBARRIER: u64 = 283;
    pub const SYS_COPY_FILE_RANGE: u64 = 285;
    pub const SYS_STATX: u64 = 291;
    pub const SYS_RSEQ: u64 = 293;
    pub const SYS_CLONE3: u64 = 435;
    pub const SYS_CLOSE_RANGE: u64 = 436;
    pub const SYS_OPENAT2: u64 = 437;
    pub const SYS_FACCESSAT2: u64 = 439;
    pub const SYS_EPOLL_PWAIT2: u64 = 441;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm64_guest_view_keeps_stateless_bits_and_cache_geometry_only() {
        // AT_HWCAP / AT_HWCAP2 of an Apple M3 Pro under Linux 6.12, then a synthetic SVE/SME/MOPS host.
        let m3 = CpuFeatures {
            hwcap: 0xefb3_ffff,
            hwcap2: 0x0012_4181,
            id_aa64isar0: 0x0021_1001_1021_2120,
            id_aa64pfr0: 0x0001_0000_0011_0011,
            dczid_el0: 4,
            ctr_el0: 0x9444_c004,
            ..CpuFeatures::default()
        };
        let g = m3.guest_view();
        assert_eq!(
            g.hwcap & (hwcap::CPUID | hwcap::PACA | hwcap::PACG | hwcap::SSBS),
            0
        );
        assert_eq!(g.hwcap2 & (hwcap2::BTI | hwcap2::MTE), 0);
        assert_eq!(g.hwcap, 0x0fb3_f7ff);
        assert_eq!(
            g.hwcap2,
            hwcap2::DCPODP | hwcap2::FLAGM2 | hwcap2::FRINT | hwcap2::BF16
        );
        assert_eq!((g.dczid_el0, g.ctr_el0), (4, 0x9444_c004));
        assert_eq!((g.id_aa64isar0, g.id_aa64pfr0), (0, 0));
        assert!(m3.is_superset_of(&g));

        let sve_host = CpuFeatures {
            hwcap: hwcap::FP | hwcap::ASIMD | hwcap::SVE | hwcap::ATOMICS,
            hwcap2: hwcap2::SVE2 | hwcap2::SME | hwcap2::MOPS,
            ..CpuFeatures::default()
        };
        let g = sve_host.guest_view();
        assert_eq!(g.hwcap, hwcap::FP | hwcap::ASIMD | hwcap::ATOMICS);
        assert_eq!(g.hwcap2, 0);

        // A restore needs the same cache geometry and every bit the guest was shown.
        let mut other = m3;
        other.dczid_el0 = 5;
        assert!(!other.is_superset_of(&m3.guest_view()));
        let mut other = m3;
        other.hwcap &= !hwcap::SHA512;
        assert!(!other.is_superset_of(&m3.guest_view()));
        let mut other = m3;
        other.hwcap &= !(hwcap::PACA | hwcap::CPUID);
        assert!(other.is_superset_of(&m3.guest_view()));
    }

    #[test]
    fn arm64_cpu_features_is_superset_checks_id_regs_and_signed_pfr0() {
        let base = CpuFeatures {
            hwcap: 0x3,
            hwcap2: 0x1,
            id_aa64isar0: 0x0010_0020,
            id_aa64isar1: 0x0000_0001,
            // FP=0x0 (present), AdvSIMD=0x1 (FP16), EL0=0x1
            id_aa64pfr0: (0x1 << 20) | 0x1,
            id_aa64pfr1: 0x1,
            id_aa64mmfr0: 0x2,
            id_aa64mmfr1: 0x1,
            dczid_el0: 4,
            ctr_el0: 0x8444_c004,
        };
        assert!(base.is_superset_of(&base));

        // Lower nibble in id_aa64isar0 must fail.
        let mut weaker = base;
        weaker.id_aa64isar0 = 0x0010_0010;
        assert!(!weaker.is_superset_of(&base));

        // Higher nibble in id_aa64isar0 succeeds.
        let mut stronger = base;
        stronger.id_aa64isar0 = 0x0020_0020;
        assert!(stronger.is_superset_of(&base));

        // Signed FP nibble: 0xF (absent) is strictly LESS than 0x0 (present).
        let mut no_fp = base;
        no_fp.id_aa64pfr0 = (0x1 << 20) | (0xF << 16) | 0x1;
        assert!(!no_fp.is_superset_of(&base));
        assert!(base.is_superset_of(&no_fp));
    }

    #[test]
    fn arm64_syscall_numbers_match_linux_abi_and_are_unique() {
        use std::collections::HashMap;
        use syscall::*;

        // Full arm64 syscall table against Linux `include/uapi/asm-generic/unistd.h`.
        let table: &[(&str, u64, u64)] = &[
            ("SYS_SETXATTR", SYS_SETXATTR, 5),
            ("SYS_LSETXATTR", SYS_LSETXATTR, 6),
            ("SYS_FSETXATTR", SYS_FSETXATTR, 7),
            ("SYS_GETXATTR", SYS_GETXATTR, 8),
            ("SYS_LGETXATTR", SYS_LGETXATTR, 9),
            ("SYS_FGETXATTR", SYS_FGETXATTR, 10),
            ("SYS_LISTXATTR", SYS_LISTXATTR, 11),
            ("SYS_LLISTXATTR", SYS_LLISTXATTR, 12),
            ("SYS_FLISTXATTR", SYS_FLISTXATTR, 13),
            ("SYS_REMOVEXATTR", SYS_REMOVEXATTR, 14),
            ("SYS_LREMOVEXATTR", SYS_LREMOVEXATTR, 15),
            ("SYS_FREMOVEXATTR", SYS_FREMOVEXATTR, 16),
            ("SYS_GETCWD", SYS_GETCWD, 17),
            ("SYS_EVENTFD2", SYS_EVENTFD2, 19),
            ("SYS_EPOLL_CREATE1", SYS_EPOLL_CREATE1, 20),
            ("SYS_EPOLL_CTL", SYS_EPOLL_CTL, 21),
            ("SYS_EPOLL_PWAIT", SYS_EPOLL_PWAIT, 22),
            ("SYS_DUP", SYS_DUP, 23),
            ("SYS_DUP3", SYS_DUP3, 24),
            ("SYS_FCNTL", SYS_FCNTL, 25),
            ("SYS_IOCTL", SYS_IOCTL, 29),
            ("SYS_FLOCK", SYS_FLOCK, 32),
            ("SYS_MKNODAT", SYS_MKNODAT, 33),
            ("SYS_MKDIRAT", SYS_MKDIRAT, 34),
            ("SYS_UNLINKAT", SYS_UNLINKAT, 35),
            ("SYS_SYMLINKAT", SYS_SYMLINKAT, 36),
            ("SYS_LINKAT", SYS_LINKAT, 37),
            ("SYS_RENAMEAT", SYS_RENAMEAT, 38),
            ("SYS_STATFS", SYS_STATFS, 43),
            ("SYS_FSTATFS", SYS_FSTATFS, 44),
            ("SYS_TRUNCATE", SYS_TRUNCATE, 45),
            ("SYS_FTRUNCATE", SYS_FTRUNCATE, 46),
            ("SYS_FACCESSAT", SYS_FACCESSAT, 48),
            ("SYS_CHDIR", SYS_CHDIR, 49),
            ("SYS_FCHDIR", SYS_FCHDIR, 50),
            ("SYS_FCHMOD", SYS_FCHMOD, 52),
            ("SYS_FCHMODAT", SYS_FCHMODAT, 53),
            ("SYS_FCHOWNAT", SYS_FCHOWNAT, 54),
            ("SYS_FCHOWN", SYS_FCHOWN, 55),
            ("SYS_OPENAT", SYS_OPENAT, 56),
            ("SYS_CLOSE", SYS_CLOSE, 57),
            ("SYS_PIPE2", SYS_PIPE2, 59),
            ("SYS_GETDENTS64", SYS_GETDENTS64, 61),
            ("SYS_LSEEK", SYS_LSEEK, 62),
            ("SYS_READ", SYS_READ, 63),
            ("SYS_WRITE", SYS_WRITE, 64),
            ("SYS_READV", SYS_READV, 65),
            ("SYS_WRITEV", SYS_WRITEV, 66),
            ("SYS_PREAD64", SYS_PREAD64, 67),
            ("SYS_PWRITE64", SYS_PWRITE64, 68),
            ("SYS_PREADV", SYS_PREADV, 69),
            ("SYS_PWRITEV", SYS_PWRITEV, 70),
            ("SYS_SENDFILE", SYS_SENDFILE, 71),
            ("SYS_PSELECT6", SYS_PSELECT6, 72),
            ("SYS_PPOLL", SYS_PPOLL, 73),
            ("SYS_SIGNALFD4", SYS_SIGNALFD4, 74),
            ("SYS_VMSPLICE", SYS_VMSPLICE, 75),
            ("SYS_SPLICE", SYS_SPLICE, 76),
            ("SYS_TEE", SYS_TEE, 77),
            ("SYS_READLINKAT", SYS_READLINKAT, 78),
            ("SYS_NEWFSTATAT", SYS_NEWFSTATAT, 79),
            ("SYS_FSTAT", SYS_FSTAT, 80),
            ("SYS_FSYNC", SYS_FSYNC, 82),
            ("SYS_FDATASYNC", SYS_FDATASYNC, 83),
            ("SYS_UTIMENSAT", SYS_UTIMENSAT, 88),
            ("SYS_CAPGET", SYS_CAPGET, 90),
            ("SYS_CAPSET", SYS_CAPSET, 91),
            ("SYS_EXIT", SYS_EXIT, 93),
            ("SYS_EXIT_GROUP", SYS_EXIT_GROUP, 94),
            ("SYS_WAITID", SYS_WAITID, 95),
            ("SYS_SET_TID_ADDRESS", SYS_SET_TID_ADDRESS, 96),
            ("SYS_UNSHARE", SYS_UNSHARE, 97),
            ("SYS_FUTEX", SYS_FUTEX, 98),
            ("SYS_SET_ROBUST_LIST", SYS_SET_ROBUST_LIST, 99),
            ("SYS_GET_ROBUST_LIST", SYS_GET_ROBUST_LIST, 100),
            ("SYS_NANOSLEEP", SYS_NANOSLEEP, 101),
            ("SYS_GETITIMER", SYS_GETITIMER, 102),
            ("SYS_SETITIMER", SYS_SETITIMER, 103),
            ("SYS_CLOCK_SETTIME", SYS_CLOCK_SETTIME, 112),
            ("SYS_CLOCK_GETTIME", SYS_CLOCK_GETTIME, 113),
            ("SYS_CLOCK_GETRES", SYS_CLOCK_GETRES, 114),
            ("SYS_CLOCK_NANOSLEEP", SYS_CLOCK_NANOSLEEP, 115),
            ("SYS_PTRACE", SYS_PTRACE, 117),
            ("SYS_SCHED_GETSCHEDULER", SYS_SCHED_GETSCHEDULER, 120),
            ("SYS_SCHED_GETPARAM", SYS_SCHED_GETPARAM, 121),
            ("SYS_SCHED_SETAFFINITY", SYS_SCHED_SETAFFINITY, 122),
            ("SYS_SCHED_GETAFFINITY", SYS_SCHED_GETAFFINITY, 123),
            ("SYS_SCHED_YIELD", SYS_SCHED_YIELD, 124),
            ("SYS_RESTART_SYSCALL", SYS_RESTART_SYSCALL, 128),
            ("SYS_KILL", SYS_KILL, 129),
            ("SYS_TKILL", SYS_TKILL, 130),
            ("SYS_TGKILL", SYS_TGKILL, 131),
            ("SYS_SIGALTSTACK", SYS_SIGALTSTACK, 132),
            ("SYS_RT_SIGSUSPEND", SYS_RT_SIGSUSPEND, 133),
            ("SYS_RT_SIGACTION", SYS_RT_SIGACTION, 134),
            ("SYS_RT_SIGPROCMASK", SYS_RT_SIGPROCMASK, 135),
            ("SYS_RT_SIGPENDING", SYS_RT_SIGPENDING, 136),
            ("SYS_RT_SIGTIMEDWAIT", SYS_RT_SIGTIMEDWAIT, 137),
            ("SYS_RT_SIGQUEUEINFO", SYS_RT_SIGQUEUEINFO, 138),
            ("SYS_RT_SIGRETURN", SYS_RT_SIGRETURN, 139),
            ("SYS_SETPRIORITY", SYS_SETPRIORITY, 140),
            ("SYS_GETPRIORITY", SYS_GETPRIORITY, 141),
            ("SYS_SETGID", SYS_SETGID, 144),
            ("SYS_SETUID", SYS_SETUID, 146),
            ("SYS_SETRESUID", SYS_SETRESUID, 147),
            ("SYS_GETRESUID", SYS_GETRESUID, 148),
            ("SYS_SETRESGID", SYS_SETRESGID, 149),
            ("SYS_GETRESGID", SYS_GETRESGID, 150),
            ("SYS_TIMES", SYS_TIMES, 153),
            ("SYS_SETPGID", SYS_SETPGID, 154),
            ("SYS_GETPGID", SYS_GETPGID, 155),
            ("SYS_GETSID", SYS_GETSID, 156),
            ("SYS_SETSID", SYS_SETSID, 157),
            ("SYS_GETGROUPS", SYS_GETGROUPS, 158),
            ("SYS_SETGROUPS", SYS_SETGROUPS, 159),
            ("SYS_UNAME", SYS_UNAME, 160),
            ("SYS_GETRLIMIT", SYS_GETRLIMIT, 163),
            ("SYS_SETRLIMIT", SYS_SETRLIMIT, 164),
            ("SYS_GETRUSAGE", SYS_GETRUSAGE, 165),
            ("SYS_UMASK", SYS_UMASK, 166),
            ("SYS_PRCTL", SYS_PRCTL, 167),
            ("SYS_GETCPU", SYS_GETCPU, 168),
            ("SYS_GETTIMEOFDAY", SYS_GETTIMEOFDAY, 169),
            ("SYS_GETPID", SYS_GETPID, 172),
            ("SYS_GETPPID", SYS_GETPPID, 173),
            ("SYS_GETUID", SYS_GETUID, 174),
            ("SYS_GETEUID", SYS_GETEUID, 175),
            ("SYS_GETGID", SYS_GETGID, 176),
            ("SYS_GETEGID", SYS_GETEGID, 177),
            ("SYS_GETTID", SYS_GETTID, 178),
            ("SYS_SYSINFO", SYS_SYSINFO, 179),
            ("SYS_SOCKET", SYS_SOCKET, 198),
            ("SYS_SOCKETPAIR", SYS_SOCKETPAIR, 199),
            ("SYS_BIND", SYS_BIND, 200),
            ("SYS_LISTEN", SYS_LISTEN, 201),
            ("SYS_ACCEPT", SYS_ACCEPT, 202),
            ("SYS_CONNECT", SYS_CONNECT, 203),
            ("SYS_GETSOCKNAME", SYS_GETSOCKNAME, 204),
            ("SYS_GETPEERNAME", SYS_GETPEERNAME, 205),
            ("SYS_SENDTO", SYS_SENDTO, 206),
            ("SYS_RECVFROM", SYS_RECVFROM, 207),
            ("SYS_SETSOCKOPT", SYS_SETSOCKOPT, 208),
            ("SYS_GETSOCKOPT", SYS_GETSOCKOPT, 209),
            ("SYS_SHUTDOWN", SYS_SHUTDOWN, 210),
            ("SYS_SENDMSG", SYS_SENDMSG, 211),
            ("SYS_RECVMSG", SYS_RECVMSG, 212),
            ("SYS_BRK", SYS_BRK, 214),
            ("SYS_MUNMAP", SYS_MUNMAP, 215),
            ("SYS_MREMAP", SYS_MREMAP, 216),
            ("SYS_CLONE", SYS_CLONE, 220),
            ("SYS_EXECVE", SYS_EXECVE, 221),
            ("SYS_MMAP", SYS_MMAP, 222),
            ("SYS_FADVISE64", SYS_FADVISE64, 223),
            ("SYS_MPROTECT", SYS_MPROTECT, 226),
            ("SYS_MSYNC", SYS_MSYNC, 227),
            ("SYS_MINCORE", SYS_MINCORE, 232),
            ("SYS_MADVISE", SYS_MADVISE, 233),
            ("SYS_ACCEPT4", SYS_ACCEPT4, 242),
            ("SYS_RECVMMSG", SYS_RECVMMSG, 243),
            ("SYS_WAIT4", SYS_WAIT4, 260),
            ("SYS_PRLIMIT64", SYS_PRLIMIT64, 261),
            ("SYS_SENDMMSG", SYS_SENDMMSG, 269),
            ("SYS_RENAMEAT2", SYS_RENAMEAT2, 276),
            ("SYS_GETRANDOM", SYS_GETRANDOM, 278),
            ("SYS_MEMFD_CREATE", SYS_MEMFD_CREATE, 279),
            ("SYS_EXECVEAT", SYS_EXECVEAT, 281),
            ("SYS_MEMBARRIER", SYS_MEMBARRIER, 283),
            ("SYS_COPY_FILE_RANGE", SYS_COPY_FILE_RANGE, 285),
            ("SYS_STATX", SYS_STATX, 291),
            ("SYS_RSEQ", SYS_RSEQ, 293),
            ("SYS_CLONE3", SYS_CLONE3, 435),
            ("SYS_CLOSE_RANGE", SYS_CLOSE_RANGE, 436),
            ("SYS_OPENAT2", SYS_OPENAT2, 437),
            ("SYS_FACCESSAT2", SYS_FACCESSAT2, 439),
            ("SYS_EPOLL_PWAIT2", SYS_EPOLL_PWAIT2, 441),
        ];

        let mut seen: HashMap<u64, &str> = HashMap::with_capacity(table.len());
        for &(name, actual, expected) in table {
            assert_eq!(actual, expected, "arm64 {name} mismatch");
            if let Some(prev) = seen.insert(actual, name) {
                panic!("duplicate arm64 syscall number {actual}: {prev} and {name}");
            }
        }
    }
}
