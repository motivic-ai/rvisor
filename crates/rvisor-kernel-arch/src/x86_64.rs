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
use rvisor_kernel_abi::signal::{
    FIRST_STD_SIGNAL, KernelSigAction, SA_ONSTACK, SA_RESTORER, SIGBUS, SIGNAL_MAX, SIGSEGV,
    SS_DISABLE, SigInfo, SigSet, SignalStack,
};

use crate::layout::{AddressRange, AddressSpaceLayout};
use crate::{Arch, ArchKind, FpStateLayout, RestoredSignalState, SignalFrameError};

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

/// x86-64 `RFLAGS` / `EFLAGS` bit definitions (`uapi/asm/processor-flags.h`).
pub mod eflags {
    /// Carry Flag (bit 0).
    pub const CF: u64 = 1 << 0;
    /// Architectural reserved bit 1 (always set in x86 EFLAGS).
    pub const FIXED: u64 = 1 << 1;
    /// Parity Flag (bit 2).
    pub const PF: u64 = 1 << 2;
    /// Auxiliary Carry Flag (bit 4).
    pub const AF: u64 = 1 << 4;
    /// Zero Flag (bit 6).
    pub const ZF: u64 = 1 << 6;
    /// Sign Flag (bit 7).
    pub const SF: u64 = 1 << 7;
    /// Trap Flag (bit 8).
    pub const TF: u64 = 1 << 8;
    /// Interrupt Enable Flag (bit 9).
    pub const IF: u64 = 1 << 9;
    /// Direction Flag (bit 10).
    pub const DF: u64 = 1 << 10;
    /// Overflow Flag (bit 11).
    pub const OF: u64 = 1 << 11;
    /// I/O Privilege Level (bits 12..=13).
    pub const IOPL: u64 = 3 << 12;
    /// Nested Task Flag (bit 14).
    pub const NT: u64 = 1 << 14;
    /// Resume Flag (bit 16).
    pub const RF: u64 = 1 << 16;
    /// Virtual-8086 Mode Flag (bit 17).
    pub const VM: u64 = 1 << 17;
    /// Alignment Check / Access Control Flag (bit 18).
    pub const AC: u64 = 1 << 18;
    /// Virtual Interrupt Flag (bit 19).
    pub const VIF: u64 = 1 << 19;
    /// Virtual Interrupt Pending Flag (bit 20).
    pub const VIP: u64 = 1 << 20;
    /// CPUID Detection Flag (bit 21).
    pub const ID: u64 = 1 << 21;

    /// Initial `RFLAGS` for a freshly started 64-bit user task (`IF | FIXED = 0x202`).
    pub const DEFAULT_USER_EFLAGS: u64 = IF | FIXED;

    /// Mask of `RFLAGS` bits restorable by `rt_sigreturn` (Linux `FIX_EFLAGS`).
    pub const RESTORABLE_MASK: u64 = AC | OF | DF | TF | SF | ZF | AF | PF | CF | RF;

    /// Alias for [`RESTORABLE_MASK`] matching the Linux kernel macro name `FIX_EFLAGS`.
    pub const FIX_EFLAGS: u64 = RESTORABLE_MASK;

    /// Mask of `RFLAGS` bits mutable via `ptrace(PTRACE_SETREGS)` (Linux `FLAG_MASK`).
    pub const PTRACE_MUTABLE_MASK: u64 = CF | PF | AF | ZF | SF | TF | DF | OF | RF | AC | NT;

    /// Strictly sanitize `saved` `RFLAGS` from a guest signal frame during `rt_sigreturn`.
    ///
    /// Restores only [`FIX_EFLAGS`] bits from `saved`, preserves `ID` from
    /// `current`, enforces `IF | FIXED`, and clears `IOPL`, `NT`, `VM`, `VIF`,
    /// `VIP`, and all architectural reserved bits.
    pub const fn sanitize_for_sigreturn(current: u64, saved: u64) -> u64 {
        (current & ID) | IF | FIXED | (saved & FIX_EFLAGS)
    }

    /// Strictly sanitize `requested` `RFLAGS` during `ptrace(PTRACE_SETREGS)`.
    pub const fn sanitize_for_ptrace(current: u64, requested: u64) -> u64 {
        (current & ID) | IF | FIXED | (requested & PTRACE_MUTABLE_MASK)
    }
}

/// Linux `arch_prctl(2)` subfunction codes (`uapi/asm/prctl.h`).
pub mod arch_prctl {
    pub const ARCH_SET_GS: u64 = 0x1001;
    pub const ARCH_SET_FS: u64 = 0x1002;
    pub const ARCH_GET_FS: u64 = 0x1003;
    pub const ARCH_GET_GS: u64 = 0x1004;
    pub const ARCH_GET_CPUID: u64 = 0x1011;
    pub const ARCH_SET_CPUID: u64 = 0x1012;
}

/// Linux `NT_*` ptrace regset identifiers on x86-64 (`uapi/linux/elf.h`).
pub mod regset {
    pub const NT_PRSTATUS: usize = 1;
    pub const NT_PRFPREG: usize = 2;
    pub const NT_X86_XSTATE: usize = 0x202;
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

/// Exact Linux x86-64 `struct user_regs_struct` layout transferred by
/// `PTRACE_GETREGS` / `PTRACE_GETREGSET(NT_PRSTATUS)` (216 bytes, zero implicit padding).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct UserRegs {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rax: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub orig_rax: u64,
    pub rip: u64,
    pub cs: u64,
    pub eflags: u64,
    pub rsp: u64,
    pub ss: u64,
    pub fs_base: u64,
    pub gs_base: u64,
    pub ds: u64,
    pub es: u64,
    pub fs: u64,
    pub gs: u64,
}

impl UserRegs {
    pub const SIZE: usize = 216;
}

/// Magic placed in `FpxSwBytes::magic1` to mark an xstate-format signal FP frame (`"FPXS"`).
pub const FP_XSTATE_MAGIC1: u32 = 0x4650_5853;
/// Trailing 32-bit sentinel at `fpstate + xstate_size` (`"FPXE"`).
pub const FP_XSTATE_MAGIC2: u32 = 0x4650_5845;
/// Byte size of `FP_XSTATE_MAGIC2`.
pub const FP_XSTATE_MAGIC2_SIZE: usize = 4;
/// Byte size of the mandatory 64-byte XSAVE header (`struct _header`) at bytes `512..576`
/// of `struct _xstate`.
pub const XSTATE_HEADER_SIZE: usize = 64;
/// Byte offset of `struct _fpx_sw_bytes` inside the 512-byte FXSAVE area.
pub const FP_SW_FRAME_OFFSET: usize = 464;
/// Required alignment of `_fpstate` on the x86-64 signal stack (64 bytes for XSAVE compatibility).
pub const FP_STATE_ALIGN: u64 = 64;

/// XSTATE component bitmap bits (`arch/x86/include/asm/fpu/types.h`).
pub const XFEATURE_MASK_FP: u64 = 1 << 0;
pub const XFEATURE_MASK_SSE: u64 = 1 << 1;
pub const XFEATURE_MASK_FPSSE: u64 = XFEATURE_MASK_FP | XFEATURE_MASK_SSE;
/// AVX 256-bit upper YMM register state (`XCR0` bit 2).
pub const XFEATURE_MASK_YMM: u64 = 1 << 2;
/// AVX-512 opmask registers `k0..=k7` (`XCR0` bit 5).
pub const XFEATURE_MASK_OPMASK: u64 = 1 << 5;
/// AVX-512 upper 256 bits of `zmm0..=zmm15` (`XCR0` bit 6).
pub const XFEATURE_MASK_ZMM_HI256: u64 = 1 << 6;
/// AVX-512 registers `zmm16..=zmm31` (`XCR0` bit 7).
pub const XFEATURE_MASK_HI16_ZMM: u64 = 1 << 7;
/// Combined AVX-512 `XCR0` component bits (`OPMASK | ZMM_HI256 | HI16_ZMM`).
pub const XFEATURE_MASK_AVX512: u64 =
    XFEATURE_MASK_OPMASK | XFEATURE_MASK_ZMM_HI256 | XFEATURE_MASK_HI16_ZMM;
pub const XFEATURE_MASK_PKRU: u64 = 1 << 9;
/// APX extended general registers `r16..r31`.
pub const XFEATURE_MASK_APX: u64 = 1 << 19;
/// The register state a guest may load into a host thread: x87, SSE, AVX, AVX-512 and
/// APX. PKRU, AMX, CET and anything newer are never taken from guest data.
pub const XFEATURE_MASK_VECTOR: u64 = XFEATURE_MASK_FPSSE
    | XFEATURE_MASK_YMM
    | XFEATURE_MASK_OPMASK
    | XFEATURE_MASK_ZMM_HI256
    | XFEATURE_MASK_HI16_ZMM
    | XFEATURE_MASK_APX;
/// Byte offset of `xstate_bv` in a standard-format XSAVE image (first word of the header).
pub const XSAVE_XSTATE_BV_OFFSET: usize = 512;
/// Bytes of the FXSAVE area that hold registers (`fcw` through `xmm15`); `416..512` is reserved.
pub const FXSAVE_REGS_SIZE: usize = 416;

/// `ucontext.uc_flags` bits (`uapi/asm/ucontext.h`).
pub const UC_FP_XSTATE: u64 = 0x1;
pub const UC_SIGCONTEXT_SS: u64 = 0x2;
pub const UC_STRICT_RESTORE_SS: u64 = 0x4;

/// Linux x86-64 `struct _header` (`xstate_hdr`, 64 bytes at offset 512 of `struct _xstate`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct XstateHeader {
    pub xfeatures: u64,
    /// Compacted-format bitmap (`xcomp_bv`; must be zero in standard signal frames).
    pub xcomp_bv: u64,
    pub reserved: [u64; 6],
}

impl XstateHeader {
    pub const SIZE: usize = XSTATE_HEADER_SIZE;

    pub fn to_le_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.xfeatures.to_le_bytes());
        out[8..16].copy_from_slice(&self.xcomp_bv.to_le_bytes());
        for (i, &w) in self.reserved.iter().enumerate() {
            let off = 16 + i * 8;
            out[off..off + 8].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn from_le_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        let mut reserved = [0u64; 6];
        for (i, slot) in reserved.iter_mut().enumerate() {
            *slot = read_u64_le(bytes, 16 + i * 8);
        }
        Self {
            xfeatures: read_u64_le(bytes, 0),
            xcomp_bv: read_u64_le(bytes, 8),
            reserved,
        }
    }
}

/// Linux `struct _fpx_sw_bytes` stored at bytes `464..512` of `_fpstate` in a signal frame (48 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct FpxSwBytes {
    pub magic1: u32,
    pub extended_size: u32,
    pub xfeatures: u64,
    pub xstate_size: u32,
    pub padding: [u32; 7],
}

impl FpxSwBytes {
    pub const SIZE: usize = 48;

    pub fn to_le_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..4].copy_from_slice(&self.magic1.to_le_bytes());
        out[4..8].copy_from_slice(&self.extended_size.to_le_bytes());
        out[8..16].copy_from_slice(&self.xfeatures.to_le_bytes());
        out[16..20].copy_from_slice(&self.xstate_size.to_le_bytes());
        for (i, &w) in self.padding.iter().enumerate() {
            let off = 20 + i * 4;
            out[off..off + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn from_le_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        let mut padding = [0u32; 7];
        for (i, slot) in padding.iter_mut().enumerate() {
            *slot = read_u32_le(bytes, 20 + i * 4);
        }
        Self {
            magic1: read_u32_le(bytes, 0),
            extended_size: read_u32_le(bytes, 4),
            xfeatures: read_u64_le(bytes, 8),
            xstate_size: read_u32_le(bytes, 16),
            padding,
        }
    }
}

/// x86-64 512-byte FXSAVE area matching Linux `struct user_fpregs_struct` / `NT_PRFPREG`.
///
/// 16-byte aligned with explicit `_reserved` and `sw_reserved` fields so there
/// are zero implicit padding bytes for deterministic snapshot hashing.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C, align(16))]
pub struct FpState {
    /// x87 FPU Control Word (`FCW` / `cwd`). Default user value: `0x037f`.
    pub fcw: u16,
    /// x87 FPU Status Word (`FSW` / `swd`).
    pub fsw: u16,
    /// Abridged x87 FPU Tag Word (`FTW` / `twd`).
    pub ftw: u16,
    /// x87 FPU Last Instruction Opcode (`FOP`).
    pub fop: u16,
    /// x87 FPU Instruction Pointer (`RIP`).
    pub rip: u64,
    /// x87 FPU Data Pointer (`RDP`).
    pub rdp: u64,
    /// SSE MXCSR control/status register. Default user value: `0x1f80`.
    pub mxcsr: u32,
    /// Supported MXCSR bit mask (`MXCSR_MASK`). Default user value: `0xffff`.
    pub mxcsr_mask: u32,
    /// 8 × 128-bit x87/MMX register slots (`st0..=st7`).
    pub st_space: [[u64; 2]; 8],
    /// 16 × 128-bit SSE XMM registers (`xmm0..=xmm15`).
    pub xmm_space: [[u64; 2]; 16],
    /// Hardware reserved area (`bytes 416..464`; must stay zero).
    pub _reserved: [u32; 12],
    /// Software reserved area (`bytes 464..512`, `_fpx_sw_bytes` in signal frames; zero here).
    pub sw_reserved: [u32; 12],
}

impl FpState {
    pub const FXSAVE_SIZE: usize = 512;
    pub const DEFAULT_FCW: u16 = 0x037f;
    pub const DEFAULT_MXCSR: u32 = 0x1f80;
    pub const DEFAULT_MXCSR_MASK: u32 = 0xffff;
    /// Intel SDM fallback `MXCSR_MASK` when hardware reports 0 (`0x0000_ffbf`).
    pub const FALLBACK_MXCSR_MASK: u32 = 0xffbf;

    /// Construct the architectural initial x86-64 user-mode FPU/SSE state
    /// (`fcw = 0x037f`, `mxcsr = 0x1f80`, `mxcsr_mask = 0xffff`).
    pub const fn default_user() -> Self {
        Self {
            fcw: Self::DEFAULT_FCW,
            fsw: 0,
            ftw: 0,
            fop: 0,
            rip: 0,
            rdp: 0,
            mxcsr: Self::DEFAULT_MXCSR,
            mxcsr_mask: Self::DEFAULT_MXCSR_MASK,
            st_space: [[0; 2]; 8],
            xmm_space: [[0; 2]; 16],
            _reserved: [0; 12],
            sw_reserved: [0; 12],
        }
    }

    /// Mask reserved upper bits in `mxcsr` against the trusted `host_mxcsr_mask`
    /// so `FXRSTOR`/`XRSTOR` cannot `#GP`, ignoring untrusted guest-supplied `mxcsr_mask`.
    ///
    /// Upper bits `16..=31` of MXCSR are architecturally reserved on x86-64 and
    /// always stripped; if `host_mxcsr_mask` is 0, Intel SDM Vol. 1 §11.6.6
    /// specifies `0x0000_ffbf` as the effective mask.
    pub fn sanitize_mxcsr_with_mask(&mut self, host_mxcsr_mask: u32) {
        let effective = if host_mxcsr_mask == 0 {
            Self::FALLBACK_MXCSR_MASK
        } else {
            host_mxcsr_mask & Self::DEFAULT_MXCSR_MASK
        };
        self.mxcsr &= effective;
        self.mxcsr_mask = effective;
    }

    /// Mask reserved bits in `mxcsr` using [`Self::DEFAULT_MXCSR_MASK`] without
    /// trusting the guest-supplied `self.mxcsr_mask`.
    pub fn sanitize_mxcsr(&mut self) {
        self.sanitize_mxcsr_with_mask(Self::DEFAULT_MXCSR_MASK);
    }

    pub fn to_le_bytes(&self) -> [u8; Self::FXSAVE_SIZE] {
        let mut out = [0u8; Self::FXSAVE_SIZE];
        out[0..2].copy_from_slice(&self.fcw.to_le_bytes());
        out[2..4].copy_from_slice(&self.fsw.to_le_bytes());
        out[4..6].copy_from_slice(&self.ftw.to_le_bytes());
        out[6..8].copy_from_slice(&self.fop.to_le_bytes());
        out[8..16].copy_from_slice(&self.rip.to_le_bytes());
        out[16..24].copy_from_slice(&self.rdp.to_le_bytes());
        out[24..28].copy_from_slice(&self.mxcsr.to_le_bytes());
        out[28..32].copy_from_slice(&self.mxcsr_mask.to_le_bytes());
        for (i, reg) in self.st_space.iter().enumerate() {
            let off = 32 + i * 16;
            out[off..off + 8].copy_from_slice(&reg[0].to_le_bytes());
            out[off + 8..off + 16].copy_from_slice(&reg[1].to_le_bytes());
        }
        for (i, reg) in self.xmm_space.iter().enumerate() {
            let off = 160 + i * 16;
            out[off..off + 8].copy_from_slice(&reg[0].to_le_bytes());
            out[off + 8..off + 16].copy_from_slice(&reg[1].to_le_bytes());
        }
        for (i, &w) in self._reserved.iter().enumerate() {
            let off = 416 + i * 4;
            out[off..off + 4].copy_from_slice(&w.to_le_bytes());
        }
        for (i, &w) in self.sw_reserved.iter().enumerate() {
            let off = 464 + i * 4;
            out[off..off + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn from_le_bytes(bytes: &[u8; Self::FXSAVE_SIZE]) -> Self {
        let mut st_space = [[0u64; 2]; 8];
        for (i, reg) in st_space.iter_mut().enumerate() {
            let off = 32 + i * 16;
            reg[0] = read_u64_le(bytes, off);
            reg[1] = read_u64_le(bytes, off + 8);
        }
        let mut xmm_space = [[0u64; 2]; 16];
        for (i, reg) in xmm_space.iter_mut().enumerate() {
            let off = 160 + i * 16;
            reg[0] = read_u64_le(bytes, off);
            reg[1] = read_u64_le(bytes, off + 8);
        }
        let mut _reserved = [0u32; 12];
        for (i, slot) in _reserved.iter_mut().enumerate() {
            *slot = read_u32_le(bytes, 416 + i * 4);
        }
        let mut sw_reserved = [0u32; 12];
        for (i, slot) in sw_reserved.iter_mut().enumerate() {
            *slot = read_u32_le(bytes, 464 + i * 4);
        }
        Self {
            fcw: read_u16_le(bytes, 0),
            fsw: read_u16_le(bytes, 2),
            ftw: read_u16_le(bytes, 4),
            fop: read_u16_le(bytes, 6),
            rip: read_u64_le(bytes, 8),
            rdp: read_u64_le(bytes, 16),
            mxcsr: read_u32_le(bytes, 24),
            mxcsr_mask: read_u32_le(bytes, 28),
            st_space,
            xmm_space,
            _reserved,
            sw_reserved,
        }
    }
}

/// Default x86-64 baseline FP/SSE state layout (512-byte FXSAVE area, 16-byte aligned).
pub const FXSAVE_FP_LAYOUT: FpStateLayout = FpStateLayout {
    size: FpState::FXSAVE_SIZE as u32,
    align: 16,
    feature_mask: XFEATURE_MASK_FPSSE,
};

/// Build an x86-64 XSAVE state layout descriptor (64-byte aligned, host-dependent size and XCR0 mask).
pub const fn xsave_fp_layout(size: u32, xcr0: u64) -> FpStateLayout {
    FpStateLayout {
        size,
        align: FP_STATE_ALIGN as u32,
        feature_mask: xcr0,
    }
}

/// Guest-observable x86-64 CPU feature descriptor recorded in scheduling shape classes and snapshots.
///
/// Captures the CPUID feature leaves, XCR0 feature mask, physical/virtual address
/// widths, and `CLFLUSH` line size with zero implicit padding bytes (72 bytes total).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct CpuFeatures {
    /// 12-byte CPUID leaf 0 vendor string (e.g. `b"AuthenticAMD"` or `b"GenuineIntel"`).
    pub vendor_id: [u8; 12],
    /// CPUID leaf 1 ECX feature bits (SSE3, PCLMULQDQ, SSSE3, FMA, SSE4.1/4.2, POPCNT, AES, XSAVE, AVX, F16C, RDRAND).
    pub leaf1_ecx: u32,
    /// CPUID leaf 1 EDX feature bits (FPU, TSC, MSR, PAE, CX8, CMOV, CLFSH, MMX, FXSR, SSE, SSE2).
    pub leaf1_edx: u32,
    /// CPUID leaf 7 subleaf 0 EBX feature bits (FSGSBASE, BMI1, AVX2, BMI2, ERMS, INVPCID, RDSEED, ADX, CLFLUSHOPT, SHA, AVX512F...).
    pub leaf7_ebx: u32,
    /// CPUID leaf 7 subleaf 0 ECX feature bits (AVX512VBMI, UMIP, PKU, VAES, VPCLMULQDQ, AVX512VNNI, RDPID...).
    pub leaf7_ecx: u32,
    /// CPUID leaf 7 subleaf 0 EDX feature bits.
    pub leaf7_edx: u32,
    /// CPUID leaf 7 subleaf 1 EAX feature bits (AVX-VNNI, AVX512-BF16...).
    pub leaf7_1_eax: u32,
    /// CPUID extended leaf `0x8000_0001` ECX feature bits (LAHF_LM, ABM, SSE4A, PREFETCHW...).
    pub ext_leaf1_ecx: u32,
    /// CPUID extended leaf `0x8000_0001` EDX feature bits (SYSCALL, NX, PDPE1GB, RDTSCP, LM).
    pub ext_leaf1_edx: u32,
    /// Guest-visible physical address width (`CPUID 0x8000_0008 EAX[7:0]`).
    pub phys_addr_bits: u8,
    /// Guest-visible linear/virtual address width (`CPUID 0x8000_0008 EAX[15:8]`).
    pub virt_addr_bits: u8,
    /// `CLFLUSH` line size in 8-byte units (`CPUID 1 EBX[15:8]`, typically `8` = 64 bytes).
    pub clflush_size: u8,
    /// Explicit alignment padding byte (must stay zero).
    pub _pad: u8,
    /// Enabled XSAVE state component mask (`XCR0`).
    pub xcr0: u64,
    /// Explicit reserved space for future CPUID extensions (must stay zero).
    pub reserved: [u64; 2],
}

/// Ring-3 guest-visible x86-64 CPUID feature bit masks and `XCR0` component mask.
///
/// Allowlist applied by [`CpuFeatures::guest_view`] so scheduling fingerprints
/// and snapshot compatibility baselines include only unprivileged ISA features
/// and exclude supervisor, privileged, hypervisor, and unmanaged state bits
/// (such as VMX, SMX, X2APIC, HYPERVISOR, APIC, MTRR, PAT, SGX, SMEP, SMAP,
/// INVPCID, MPX, UMIP, PKU, OSPKE, PKS, LA57, AMX, MD_CLEAR, IBRS/IBPB, STIBP,
/// SSBD, and SVM).
pub mod cpuid_guest {
    use super::{
        XFEATURE_MASK_FPSSE, XFEATURE_MASK_HI16_ZMM, XFEATURE_MASK_OPMASK, XFEATURE_MASK_YMM,
        XFEATURE_MASK_ZMM_HI256,
    };

    /// `CPUID(1).ECX` bit 27 (`OSXSAVE`): OS has enabled `XSETBV`/`XGETBV` and `XCR0`.
    pub const LEAF1_ECX_OSXSAVE: u32 = 1 << 27;
    /// `CPUID(1).ECX` bit 28 (`AVX`): 256-bit AVX instruction set.
    pub const LEAF1_ECX_AVX: u32 = 1 << 28;

    /// Ring-3 guest-visible bits of `CPUID(1).ECX`:
    /// SSE3 (0), PCLMULQDQ (1), SSSE3 (9), FMA (12), CX16 (13), SSE4.1 (19),
    /// SSE4.2 (20), MOVBE (22), POPCNT (23), AES (25), XSAVE (26), OSXSAVE (27),
    /// AVX (28), F16C (29), RDRAND (30).
    pub const LEAF1_ECX: u32 = (1 << 0)
        | (1 << 1)
        | (1 << 9)
        | (1 << 12)
        | (1 << 13)
        | (1 << 19)
        | (1 << 20)
        | (1 << 22)
        | (1 << 23)
        | (1 << 25)
        | (1 << 26)
        | LEAF1_ECX_OSXSAVE
        | LEAF1_ECX_AVX
        | (1 << 29)
        | (1 << 30);

    /// Ring-3 guest-visible bits of `CPUID(1).EDX`:
    /// FPU (0), TSC (4), CX8 (8), CMOV (15), CLFSH (19), MMX (23), FXSR (24),
    /// SSE (25), SSE2 (26).
    pub const LEAF1_EDX: u32 = (1 << 0)
        | (1 << 4)
        | (1 << 8)
        | (1 << 15)
        | (1 << 19)
        | (1 << 23)
        | (1 << 24)
        | (1 << 25)
        | (1 << 26);

    /// Ring-3 guest-visible bits of `CPUID(7, 0).EBX`:
    /// FSGSBASE (0), BMI1 (3), HLE (4), AVX2 (5), BMI2 (8), ERMS (9), RTM (11),
    /// AVX512F (16), AVX512DQ (17), RDSEED (18), ADX (19), AVX512_IFMA (21),
    /// CLFLUSHOPT (23), CLWB (24), AVX512PF (26), AVX512ER (27), AVX512CD (28),
    /// SHA (29), AVX512BW (30), AVX512VL (31).
    pub const LEAF7_EBX: u32 = (1 << 0)
        | (1 << 3)
        | (1 << 4)
        | (1 << 5)
        | (1 << 8)
        | (1 << 9)
        | (1 << 11)
        | (1 << 16)
        | (1 << 17)
        | (1 << 18)
        | (1 << 19)
        | (1 << 21)
        | (1 << 23)
        | (1 << 24)
        | (1 << 26)
        | (1 << 27)
        | (1 << 28)
        | (1 << 29)
        | (1 << 30)
        | (1 << 31);

    /// Ring-3 guest-visible bits of `CPUID(7, 0).ECX`:
    /// PREFETCHWT1 (0), AVX512_VBMI (1), AVX512_VBMI2 (6), GFNI (8), VAES (9),
    /// VPCLMULQDQ (10), AVX512_VNNI (11), AVX512_BITALG (12),
    /// AVX512_VPOPCNTDQ (14), RDPID (22), CLDEMOTE (25), MOVDIRI (27),
    /// MOVDIR64B (28).
    pub const LEAF7_ECX: u32 = (1 << 0)
        | (1 << 1)
        | (1 << 6)
        | (1 << 8)
        | (1 << 9)
        | (1 << 10)
        | (1 << 11)
        | (1 << 12)
        | (1 << 14)
        | (1 << 22)
        | (1 << 25)
        | (1 << 27)
        | (1 << 28);

    /// Ring-3 guest-visible bits of `CPUID(7, 0).EDX`:
    /// AVX512_4VNNIW (2), AVX512_4FMAPS (3), FSRM (4), AVX512_VP2INTERSECT (8),
    /// SERIALIZE (14), AVX512_FP16 (23).
    pub const LEAF7_EDX: u32 = (1 << 2) | (1 << 3) | (1 << 4) | (1 << 8) | (1 << 14) | (1 << 23);

    /// Ring-3 guest-visible bits of `CPUID(7, 1).EAX`:
    /// SHA512 (0), SM3 (1), SM4 (2), RAO_INT (3), AVX_VNNI (4), AVX512_BF16 (5),
    /// CMPCCXADD (7), FZRM (10), FSRS (11), FSRC (12), AVX_IFMA (23).
    pub const LEAF7_1_EAX: u32 = (1 << 0)
        | (1 << 1)
        | (1 << 2)
        | (1 << 3)
        | (1 << 4)
        | (1 << 5)
        | (1 << 7)
        | (1 << 10)
        | (1 << 11)
        | (1 << 12)
        | (1 << 23);

    /// Ring-3 guest-visible bits of `CPUID(0x8000_0001).ECX`:
    /// LAHF_LM (0), ABM (5), SSE4A (6), MISALIGNSSE (7), PREFETCHW (8),
    /// XOP (11), FMA4 (16), TBM (21).
    pub const EXT_LEAF1_ECX: u32 =
        (1 << 0) | (1 << 5) | (1 << 6) | (1 << 7) | (1 << 8) | (1 << 11) | (1 << 16) | (1 << 21);

    /// Ring-3 guest-visible bits of `CPUID(0x8000_0001).EDX`:
    /// SYSCALL (11), NX (20), RDTSCP (27), LM (29).
    pub const EXT_LEAF1_EDX: u32 = (1 << 11) | (1 << 20) | (1 << 27) | (1 << 29);

    /// Ring-3 guest-visible `XCR0` component bits:
    /// x87 + SSE (`FPSSE`), AVX (`YMM`), and AVX-512 (`OPMASK | ZMM_HI256 | HI16_ZMM`).
    pub const XCR0: u64 = XFEATURE_MASK_FPSSE
        | XFEATURE_MASK_YMM
        | XFEATURE_MASK_OPMASK
        | XFEATURE_MASK_ZMM_HI256
        | XFEATURE_MASK_HI16_ZMM;

    /// Dependent CPUID bits cleared when AVX (`YMM`) is unavailable.
    pub(crate) const LEAF1_ECX_AVX_DEPS: u32 = (1 << 12) | (1 << 28) | (1 << 29);
    pub(crate) const LEAF7_EBX_AVX_DEPS: u32 = 1 << 5;
    pub(crate) const LEAF7_ECX_AVX_DEPS: u32 = (1 << 9) | (1 << 10);
    pub(crate) const LEAF7_1_EAX_AVX_DEPS: u32 = (1 << 4) | (1 << 23);
    pub(crate) const EXT_LEAF1_ECX_AVX_DEPS: u32 = (1 << 11) | (1 << 16);

    /// Dependent CPUID bits cleared when AVX-512 (`OPMASK | ZMM_HI256 | HI16_ZMM`) is unavailable.
    pub(crate) const LEAF7_EBX_AVX512F: u32 = 1 << 16;
    pub(crate) const LEAF7_EBX_AVX512_DEPS: u32 = (1 << 16)
        | (1 << 17)
        | (1 << 21)
        | (1 << 26)
        | (1 << 27)
        | (1 << 28)
        | (1 << 30)
        | (1 << 31);
    pub(crate) const LEAF7_ECX_AVX512_DEPS: u32 =
        (1 << 1) | (1 << 6) | (1 << 11) | (1 << 12) | (1 << 14);
    pub(crate) const LEAF7_EDX_AVX512_DEPS: u32 = (1 << 2) | (1 << 3) | (1 << 8) | (1 << 23);
    pub(crate) const LEAF7_1_EAX_AVX512_DEPS: u32 = 1 << 5;
}

impl CpuFeatures {
    /// Returns `true` if a host exposing `self` satisfies all feature bits,
    /// XCR0 components, and geometry required by `baseline`.
    pub const fn is_superset_of(&self, baseline: &Self) -> bool {
        (self.leaf1_ecx & baseline.leaf1_ecx) == baseline.leaf1_ecx
            && (self.leaf1_edx & baseline.leaf1_edx) == baseline.leaf1_edx
            && (self.leaf7_ebx & baseline.leaf7_ebx) == baseline.leaf7_ebx
            && (self.leaf7_ecx & baseline.leaf7_ecx) == baseline.leaf7_ecx
            && (self.leaf7_edx & baseline.leaf7_edx) == baseline.leaf7_edx
            && (self.leaf7_1_eax & baseline.leaf7_1_eax) == baseline.leaf7_1_eax
            && (self.ext_leaf1_ecx & baseline.ext_leaf1_ecx) == baseline.ext_leaf1_ecx
            && (self.ext_leaf1_edx & baseline.ext_leaf1_edx) == baseline.ext_leaf1_edx
            && (self.xcr0 & baseline.xcr0) == baseline.xcr0
            && (self.reserved[0] & baseline.reserved[0]) == baseline.reserved[0]
            && (self.reserved[1] & baseline.reserved[1]) == baseline.reserved[1]
            && (baseline.clflush_size == 0 || self.clflush_size == baseline.clflush_size)
            && self.virt_addr_bits >= baseline.virt_addr_bits
            && self.phys_addr_bits >= baseline.phys_addr_bits
    }

    /// Return the normalized Ring-3 guest-visible CPU feature view for `self`.
    ///
    /// Applies the [`cpuid_guest`] allowlist to every CPUID leaf and `XCR0`,
    /// clears `vendor_id`, `_pad`, and `reserved` for deterministic hashing,
    /// enforces architectural `OSXSAVE`/`AVX`/`AVX-512` `XCR0` consistency,
    /// and preserves `clflush_size`, `phys_addr_bits`, and `virt_addr_bits`.
    ///
    /// This projection is idempotent (`f.guest_view().guest_view() == f.guest_view()`)
    /// and always satisfied by its source (`f.is_superset_of(&f.guest_view())`).
    pub const fn guest_view(&self) -> Self {
        let mut leaf1_ecx = self.leaf1_ecx & cpuid_guest::LEAF1_ECX;
        let leaf1_edx = self.leaf1_edx & cpuid_guest::LEAF1_EDX;
        let mut leaf7_ebx = self.leaf7_ebx & cpuid_guest::LEAF7_EBX;
        let mut leaf7_ecx = self.leaf7_ecx & cpuid_guest::LEAF7_ECX;
        let mut leaf7_edx = self.leaf7_edx & cpuid_guest::LEAF7_EDX;
        let mut leaf7_1_eax = self.leaf7_1_eax & cpuid_guest::LEAF7_1_EAX;
        let mut ext_leaf1_ecx = self.ext_leaf1_ecx & cpuid_guest::EXT_LEAF1_ECX;
        let ext_leaf1_edx = self.ext_leaf1_edx & cpuid_guest::EXT_LEAF1_EDX;

        let mut xcr0 = if (leaf1_ecx & cpuid_guest::LEAF1_ECX_OSXSAVE) == 0 {
            0
        } else {
            self.xcr0 & cpuid_guest::XCR0
        };
        let has_avx =
            (xcr0 & XFEATURE_MASK_YMM) != 0 && (leaf1_ecx & cpuid_guest::LEAF1_ECX_AVX) != 0;
        if !has_avx {
            xcr0 &= !(XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512);
            leaf1_ecx &= !cpuid_guest::LEAF1_ECX_AVX_DEPS;
            leaf7_ebx &= !cpuid_guest::LEAF7_EBX_AVX_DEPS;
            leaf7_ecx &= !cpuid_guest::LEAF7_ECX_AVX_DEPS;
            leaf7_1_eax &= !cpuid_guest::LEAF7_1_EAX_AVX_DEPS;
            ext_leaf1_ecx &= !cpuid_guest::EXT_LEAF1_ECX_AVX_DEPS;
        }
        let has_avx512 = has_avx
            && (leaf7_ebx & cpuid_guest::LEAF7_EBX_AVX512F) != 0
            && (xcr0 & XFEATURE_MASK_AVX512) == XFEATURE_MASK_AVX512;
        if !has_avx512 {
            xcr0 &= !XFEATURE_MASK_AVX512;
            leaf7_ebx &= !cpuid_guest::LEAF7_EBX_AVX512_DEPS;
            leaf7_ecx &= !cpuid_guest::LEAF7_ECX_AVX512_DEPS;
            leaf7_edx &= !cpuid_guest::LEAF7_EDX_AVX512_DEPS;
            leaf7_1_eax &= !cpuid_guest::LEAF7_1_EAX_AVX512_DEPS;
        }

        Self {
            vendor_id: [0; 12],
            leaf1_ecx,
            leaf1_edx,
            leaf7_ebx,
            leaf7_ecx,
            leaf7_edx,
            leaf7_1_eax,
            ext_leaf1_ecx,
            ext_leaf1_edx,
            phys_addr_bits: self.phys_addr_bits,
            virt_addr_bits: self.virt_addr_bits,
            clflush_size: self.clflush_size,
            _pad: 0,
            xcr0,
            reserved: [0; 2],
        }
    }
}

/// x86-64 guest general register state passed across `Platform::run` (216 bytes, zero padding).
///
/// Identical to Linux `struct user_regs_struct` ([`UserRegs`]). Floating-point /
/// XSAVE state ([`FpState`] or variable-sized XSAVE buffer) is stored separately
/// rather than copied by value on every trap.
pub type Regs = UserRegs;

impl UserRegs {
    /// Platform-backend helper: snapshot `rax` into `orig_rax` upon syscall entry
    /// (used by KVM and seccomp-trap backends before returning `Exit::Syscall`;
    /// Linux `PTRACE_SYSEMU` already populates `orig_rax` and overwrites `rax = -ENOSYS`).
    pub fn save_orig_rax(&mut self) {
        self.orig_rax = self.rax;
    }

    /// Rewind `rip` by one `syscall` instruction (2 bytes) and restore `rax = orig_rax`.
    pub fn prepare_syscall_restart(&mut self) {
        self.rip = self.rip.wrapping_sub(SYSCALL_INSN_LEN);
        self.rax = self.orig_rax;
    }

    /// Rewind `rip` by one `syscall` instruction (2 bytes) and set `rax = SYS_RESTART_SYSCALL` (219).
    pub fn prepare_restart_syscall_block(&mut self) {
        self.rip = self.rip.wrapping_sub(SYSCALL_INSN_LEN);
        self.rax = syscall::SYS_RESTART_SYSCALL;
    }
}

/// Default x86-64 FP/SIMD state layout (512-byte FXSAVE area), matching `arm64::DEFAULT_FP_LAYOUT`.
pub const DEFAULT_FP_LAYOUT: FpStateLayout = FXSAVE_FP_LAYOUT;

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

/// Exact Linux x86-64 `struct sigcontext` (`uapi/asm/sigcontext.h`, 256 bytes, zero implicit padding).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct SigContext {
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub rdx: u64,
    pub rax: u64,
    pub rcx: u64,
    pub rsp: u64,
    pub rip: u64,
    pub eflags: u64,
    pub cs: u16,
    pub gs: u16,
    pub fs: u16,
    pub ss: u16,
    pub err: u64,
    pub trapno: u64,
    pub oldmask: u64,
    pub cr2: u64,
    pub fpstate: u64,
    pub reserved1: [u64; 8],
}

impl SigContext {
    pub const SIZE: usize = 256;

    pub fn to_le_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        let words = [
            self.r8,
            self.r9,
            self.r10,
            self.r11,
            self.r12,
            self.r13,
            self.r14,
            self.r15,
            self.rdi,
            self.rsi,
            self.rbp,
            self.rbx,
            self.rdx,
            self.rax,
            self.rcx,
            self.rsp,
            self.rip,
            self.eflags,
        ];
        for (i, w) in words.iter().enumerate() {
            out[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
        }
        out[144..146].copy_from_slice(&self.cs.to_le_bytes());
        out[146..148].copy_from_slice(&self.gs.to_le_bytes());
        out[148..150].copy_from_slice(&self.fs.to_le_bytes());
        out[150..152].copy_from_slice(&self.ss.to_le_bytes());
        out[152..160].copy_from_slice(&self.err.to_le_bytes());
        out[160..168].copy_from_slice(&self.trapno.to_le_bytes());
        out[168..176].copy_from_slice(&self.oldmask.to_le_bytes());
        out[176..184].copy_from_slice(&self.cr2.to_le_bytes());
        out[184..192].copy_from_slice(&self.fpstate.to_le_bytes());
        for (i, &w) in self.reserved1.iter().enumerate() {
            let off = 192 + i * 8;
            out[off..off + 8].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn from_le_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        let mut reserved1 = [0u64; 8];
        for (i, slot) in reserved1.iter_mut().enumerate() {
            *slot = read_u64_le(bytes, 192 + i * 8);
        }
        Self {
            r8: read_u64_le(bytes, 0),
            r9: read_u64_le(bytes, 8),
            r10: read_u64_le(bytes, 16),
            r11: read_u64_le(bytes, 24),
            r12: read_u64_le(bytes, 32),
            r13: read_u64_le(bytes, 40),
            r14: read_u64_le(bytes, 48),
            r15: read_u64_le(bytes, 56),
            rdi: read_u64_le(bytes, 64),
            rsi: read_u64_le(bytes, 72),
            rbp: read_u64_le(bytes, 80),
            rbx: read_u64_le(bytes, 88),
            rdx: read_u64_le(bytes, 96),
            rax: read_u64_le(bytes, 104),
            rcx: read_u64_le(bytes, 112),
            rsp: read_u64_le(bytes, 120),
            rip: read_u64_le(bytes, 128),
            eflags: read_u64_le(bytes, 136),
            cs: read_u16_le(bytes, 144),
            gs: read_u16_le(bytes, 146),
            fs: read_u16_le(bytes, 148),
            ss: read_u16_le(bytes, 150),
            err: read_u64_le(bytes, 152),
            trapno: read_u64_le(bytes, 160),
            oldmask: read_u64_le(bytes, 168),
            cr2: read_u64_le(bytes, 176),
            fpstate: read_u64_le(bytes, 184),
            reserved1,
        }
    }
}

/// Exact Linux kernel x86-64 `struct ucontext` (`uapi/asm-generic/ucontext.h`, 304 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct UContext {
    pub uc_flags: u64,
    pub uc_link: u64,
    pub uc_stack: SignalStack,
    pub uc_mcontext: SigContext,
    pub uc_sigmask: SigSet,
}

impl UContext {
    pub const SIZE: usize = 304;

    pub fn to_le_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.uc_flags.to_le_bytes());
        out[8..16].copy_from_slice(&self.uc_link.to_le_bytes());
        out[16..24].copy_from_slice(&self.uc_stack.sp.to_le_bytes());
        out[24..28].copy_from_slice(&self.uc_stack.flags.to_le_bytes());
        out[28..32].copy_from_slice(&self.uc_stack._pad.to_le_bytes());
        out[32..40].copy_from_slice(&self.uc_stack.size.to_le_bytes());
        out[40..296].copy_from_slice(&self.uc_mcontext.to_le_bytes());
        out[296..304].copy_from_slice(&self.uc_sigmask.0.to_le_bytes());
        out
    }

    pub fn from_le_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        let mc_bytes: &[u8; SigContext::SIZE] = bytes[40..296].try_into().unwrap();
        Self {
            uc_flags: read_u64_le(bytes, 0),
            uc_link: read_u64_le(bytes, 8),
            uc_stack: SignalStack {
                sp: read_u64_le(bytes, 16),
                flags: read_u32_le(bytes, 24),
                _pad: read_u32_le(bytes, 28),
                size: read_u64_le(bytes, 32),
            },
            uc_mcontext: SigContext::from_le_bytes(mc_bytes),
            uc_sigmask: SigSet(read_u64_le(bytes, 296)),
        }
    }
}

/// Fixed header size of Linux x86-64 `struct rt_sigframe`:
/// `pretcode` (8) + `ucontext` (304) + `siginfo` (128) = 440 bytes.
pub const RT_SIGFRAME_HEADER_SIZE: usize = 8 + UContext::SIZE + SigInfo::SIZE;

/// Minimum `xstate_size` for an xstate-format `_fpstate` (`FXSAVE` 512B + `XstateHeader` 64B = 576 bytes).
pub const XSTATE_MIN_SIZE: usize = FpState::FXSAVE_SIZE + XSTATE_HEADER_SIZE;

/// Total size of the baseline xstate signal FP frame (`struct _xstate` + `FP_XSTATE_MAGIC2`):
/// 512 (FXSAVE) + 64 (`xstate_hdr`) + 4 (`FP_XSTATE_MAGIC2`) = 580 bytes.
pub const FPSTATE_TOTAL_SIZE: usize = XSTATE_MIN_SIZE + FP_XSTATE_MAGIC2_SIZE;

/// `xstate_size` of the `_fpstate` a signal frame carries for a platform whose FP state
/// has `layout`: the whole image for an XSAVE layout, the 576-byte baseline for FXSAVE.
pub const fn sigframe_xstate_size(layout: FpStateLayout) -> usize {
    if layout.size as usize > XSTATE_MIN_SIZE {
        layout.size as usize
    } else {
        XSTATE_MIN_SIZE
    }
}

/// The most stack an `rt_sigframe` with an `_fpstate` of `xstate_size` bytes takes below
/// the top of an alternate stack (`AT_MINSIGSTKSZ`).
pub const fn rt_sigframe_max_size(xstate_size: usize) -> u64 {
    (RT_SIGFRAME_HEADER_SIZE + xstate_size + FP_XSTATE_MAGIC2_SIZE) as u64 + FP_STATE_ALIGN + 16
}

/// Built Linux x86-64 `rt_sigframe` ready to write into guest stack memory at `frame_sp`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuiltSignalFrame {
    /// Handler entry `%rsp` (`(frame_sp + 8) % 16 == 0`); points to `pretcode`.
    pub frame_sp: u64,
    /// Guest address of `ucontext_t` (`frame_sp + 8`, 16-byte aligned; passed in `%rdx`).
    pub ucontext_addr: u64,
    /// Guest address of `siginfo_t` (`frame_sp + 8 + 304`; passed in `%rsi`).
    pub siginfo_addr: u64,
    /// Guest address of 64-byte-aligned `_fpstate` (stored in `uc_mcontext.fpstate`).
    pub fpstate_addr: u64,
    /// Contiguous frame bytes covering `[frame_sp, fpstate_addr + xstate_size + 4)`.
    pub bytes: Vec<u8>,
    /// General register state prepared for entering the signal handler.
    pub handler_regs: Regs,
    /// Clean floating-point / SSE state prepared for entering the signal handler.
    pub handler_fp: FpState,
}

/// Returns `true` if `addr` is a canonical user address strictly below `X86_64_LAYOUT.guest_max_addr`
/// (i.e. outside the upper Rule H2 `stub_reserved` hole).
#[inline]
pub const fn is_guest_user_addr(addr: u64) -> bool {
    is_canonical_user_addr(addr) && addr < X86_64_LAYOUT.guest_max_addr
}

/// Build a Linux x86-64 `rt_sigframe` and compute handler-entry registers and FPU state.
///
/// Layout on the guest stack from lowest address (`frame_sp`) upward:
/// - `[frame_sp .. frame_sp + 8)`: `pretcode` return address (`action.restorer` if `SA_RESTORER`,
///   else `X86_64_LAYOUT.sigreturn_trampoline_addr`)
/// - `[frame_sp + 8 .. frame_sp + 312)`: `ucontext_t` (`UContext`, 304 bytes)
/// - `[frame_sp + 312 .. frame_sp + 440)`: `siginfo_t` (`SigInfo`, 128 bytes)
/// - `[fpstate_addr .. fpstate_addr + 580)`: 64-byte-aligned `struct _xstate`:
///   FXSAVE (0..464) + `_fpx_sw_bytes` (`FP_XSTATE_MAGIC1`, 464..512) +
///   64-byte `XstateHeader` (512..576) + trailing `FP_XSTATE_MAGIC2` (576..580).
///   This is the FXSAVE-only frame; [`build_rt_sigframe_xsave`] carries the extended state.
///
/// Respects the 128-byte System V AMD64 red zone on the normal stack (skipping
/// the red zone ONLY when switching onto an enabled `SA_ONSTACK` altstack), enforces
/// `(handler_rsp + 8) % 16 == 0`, clears `DF`/`TF`/`RF` in `eflags`, and resets
/// handler FPU state to [`FpState::default_user`].
pub fn build_rt_sigframe(
    regs: &Regs,
    fp: &FpState,
    action: &KernelSigAction,
    info: &SigInfo,
    sigmask: SigSet,
    altstack: SignalStack,
) -> Result<BuiltSignalFrame, SignalFrameError> {
    build_frame(regs, FrameFp::Fxsave(fp), action, info, sigmask, altstack)
}

/// [`build_rt_sigframe`] with the whole XSAVE state: `_fpstate` is `xsave`, a
/// standard-format (not compacted) XSAVE image as `Platform::get_fp_state` returns it for
/// an [`xsave_fp_layout`], followed by `FP_XSTATE_MAGIC2`. That is the frame Linux writes
/// on a host whose signal frames have `xstate_size == xsave.len()` and
/// `xfeatures == xfeatures`.
pub fn build_rt_sigframe_xsave(
    regs: &Regs,
    xsave: &[u8],
    xfeatures: u64,
    action: &KernelSigAction,
    info: &SigInfo,
    sigmask: SigSet,
    altstack: SignalStack,
) -> Result<BuiltSignalFrame, SignalFrameError> {
    if xsave.len() < XSTATE_MIN_SIZE || u32::try_from(xsave.len() + FP_XSTATE_MAGIC2_SIZE).is_err()
    {
        return Err(SignalFrameError::InvalidFpState);
    }
    let fp = FrameFp::Xsave {
        image: xsave,
        xfeatures,
    };
    build_frame(regs, fp, action, info, sigmask, altstack)
}

enum FrameFp<'a> {
    Fxsave(&'a FpState),
    Xsave { image: &'a [u8], xfeatures: u64 },
}

fn build_frame(
    regs: &Regs,
    fp: FrameFp<'_>,
    action: &KernelSigAction,
    info: &SigInfo,
    sigmask: SigSet,
    altstack: SignalStack,
) -> Result<BuiltSignalFrame, SignalFrameError> {
    let xstate_size = match fp {
        FrameFp::Fxsave(_) => XSTATE_MIN_SIZE,
        FrameFp::Xsave { image, .. } => image.len(),
    };
    let fpstate_total = xstate_size + FP_XSTATE_MAGIC2_SIZE;
    if info.signo < FIRST_STD_SIGNAL || info.signo > SIGNAL_MAX {
        return Err(SignalFrameError::InvalidSignal(info.signo));
    }
    if !is_guest_user_addr(action.handler) {
        return Err(SignalFrameError::InvalidAddress(action.handler));
    }

    let pretcode = if (action.flags & SA_RESTORER) != 0 {
        action.restorer
    } else {
        X86_64_LAYOUT.sigreturn_trampoline_addr
    };
    if !is_guest_user_addr(pretcode) {
        return Err(SignalFrameError::InvalidAddress(pretcode));
    }

    let alt_enabled = (altstack.flags & SS_DISABLE) == 0 && altstack.size > 0;
    let alt_end = if alt_enabled {
        altstack
            .sp
            .checked_add(altstack.size)
            .ok_or(SignalFrameError::AltStackTooSmall)?
    } else {
        0
    };
    // Match Linux `on_sig_stack(sp)`: downward-growing stack occupies `(ss_sp, ss_sp + ss_size]`.
    let on_altstack = alt_enabled && regs.rsp > altstack.sp && regs.rsp <= alt_end;
    let switch_to_altstack = (action.flags & SA_ONSTACK) != 0 && alt_enabled && !on_altstack;

    // Skip the 128-byte System V red zone ONLY when switching onto a fresh altstack.
    let base_sp = if switch_to_altstack {
        alt_end
    } else {
        regs.rsp
            .checked_sub(RED_ZONE_SIZE)
            .ok_or(SignalFrameError::StackOverflow)?
    };

    // Place 64-byte-aligned _fpstate (XSAVE image + trailing FP_XSTATE_MAGIC2) below base_sp.
    let fpstate_raw =
        base_sp
            .checked_sub(fpstate_total as u64)
            .ok_or(if switch_to_altstack || on_altstack {
                SignalFrameError::AltStackTooSmall
            } else {
                SignalFrameError::StackOverflow
            })?;
    let fpstate_addr = fpstate_raw & !(FP_STATE_ALIGN - 1);
    let fpstate_end = fpstate_addr
        .checked_add(fpstate_total as u64)
        .ok_or(SignalFrameError::StackOverflow)?;

    // Place pretcode + ucontext + siginfo below fpstate with (frame_sp + 8) % 16 == 0.
    let frame_raw = fpstate_addr
        .checked_sub(RT_SIGFRAME_HEADER_SIZE as u64)
        .ok_or(if switch_to_altstack || on_altstack {
            SignalFrameError::AltStackTooSmall
        } else {
            SignalFrameError::StackOverflow
        })?;
    let frame_sp =
        (frame_raw & !15u64)
            .checked_sub(8)
            .ok_or(if switch_to_altstack || on_altstack {
                SignalFrameError::AltStackTooSmall
            } else {
                SignalFrameError::StackOverflow
            })?;

    if (switch_to_altstack || on_altstack) && frame_sp < altstack.sp {
        return Err(SignalFrameError::AltStackTooSmall);
    }

    let total_len_u64 = fpstate_end
        .checked_sub(frame_sp)
        .ok_or(SignalFrameError::StackOverflow)?;
    if !X86_64_LAYOUT.is_user_mappable(frame_sp, total_len_u64) {
        return Err(SignalFrameError::StackOverflow);
    }

    let ucontext_addr = frame_sp + 8;
    let siginfo_addr = ucontext_addr + UContext::SIZE as u64;

    // Only populate `cr2` for kernel-generated fault signals (`si_code > 0`);
    // user-sent signals (`SI_USER`, `SI_TKILL`, etc., `si_code <= 0`) carry
    // `(si_pid, si_uid)` in `info.fields[0..8]`, not a faulting address.
    let cr2 = if (info.signo == SIGSEGV || info.signo == SIGBUS) && info.code > 0 {
        info.addr()
    } else {
        0
    };

    let sigcontext = SigContext {
        r8: regs.r8,
        r9: regs.r9,
        r10: regs.r10,
        r11: regs.r11,
        r12: regs.r12,
        r13: regs.r13,
        r14: regs.r14,
        r15: regs.r15,
        rdi: regs.rdi,
        rsi: regs.rsi,
        rbp: regs.rbp,
        rbx: regs.rbx,
        rdx: regs.rdx,
        rax: regs.rax,
        rcx: regs.rcx,
        rsp: regs.rsp,
        rip: regs.rip,
        eflags: regs.eflags,
        cs: regs.cs as u16,
        gs: 0,
        fs: 0,
        ss: regs.ss as u16,
        err: 0,
        trapno: 0,
        oldmask: sigmask.0,
        cr2,
        fpstate: fpstate_addr,
        reserved1: [0; 8],
    };

    let ucontext = UContext {
        uc_flags: UC_FP_XSTATE | UC_SIGCONTEXT_SS | UC_STRICT_RESTORE_SS,
        uc_link: 0,
        uc_stack: altstack,
        uc_mcontext: sigcontext,
        uc_sigmask: sigmask,
    };

    let total_len = usize::try_from(total_len_u64).map_err(|_| SignalFrameError::StackOverflow)?;
    let mut bytes = vec![0u8; total_len];

    // Write pretcode, ucontext, siginfo.
    bytes[0..8].copy_from_slice(&pretcode.to_le_bytes());
    bytes[8..8 + UContext::SIZE].copy_from_slice(&ucontext.to_le_bytes());
    let siginfo_off = 8 + UContext::SIZE;
    bytes[siginfo_off..siginfo_off + 4].copy_from_slice(&info.signo.to_le_bytes());
    bytes[siginfo_off + 4..siginfo_off + 8].copy_from_slice(&info.errno.to_le_bytes());
    bytes[siginfo_off + 8..siginfo_off + 12].copy_from_slice(&info.code.to_le_bytes());
    bytes[siginfo_off + 12..siginfo_off + 16].copy_from_slice(&info._pad.to_le_bytes());
    bytes[siginfo_off + 16..siginfo_off + SigInfo::SIZE].copy_from_slice(&info.fields);

    // Write `struct _xstate`:
    // - 0..464: FXSAVE state
    // - 464..512: `_fpx_sw_bytes` (`magic1 = FP_XSTATE_MAGIC1`, `xstate_size`, `extended_size = xstate_size + 4`)
    // - 512..576: 64-byte `XstateHeader` (`xfeatures` always has FP | SSE, as Linux sets them; rest zero)
    // - 576..xstate_size: extended state components (XSAVE layout only)
    // - xstate_size..+4: `FP_XSTATE_MAGIC2`
    let fp_off = (fpstate_addr - frame_sp) as usize;
    let fpstate = &mut bytes[fp_off..fp_off + fpstate_total];
    let (frame_xfeatures, xstate_bv) = match fp {
        FrameFp::Fxsave(fp) => {
            fpstate[..FP_SW_FRAME_OFFSET].copy_from_slice(&fp.to_le_bytes()[..FP_SW_FRAME_OFFSET]);
            (XFEATURE_MASK_FPSSE, XFEATURE_MASK_FPSSE)
        }
        FrameFp::Xsave { image, xfeatures } => {
            fpstate[..xstate_size].copy_from_slice(image);
            let bv = read_u64_le(image, XSAVE_XSTATE_BV_OFFSET) & xfeatures;
            (xfeatures, bv | XFEATURE_MASK_FPSSE)
        }
    };
    let sw_bytes = FpxSwBytes {
        magic1: FP_XSTATE_MAGIC1,
        extended_size: fpstate_total as u32,
        xfeatures: frame_xfeatures,
        xstate_size: xstate_size as u32,
        padding: [0; 7],
    };
    fpstate[FP_SW_FRAME_OFFSET..FpState::FXSAVE_SIZE].copy_from_slice(&sw_bytes.to_le_bytes());
    let xstate_hdr = XstateHeader {
        xfeatures: xstate_bv,
        xcomp_bv: 0,
        reserved: [0; 6],
    };
    fpstate[FpState::FXSAVE_SIZE..XSTATE_MIN_SIZE].copy_from_slice(&xstate_hdr.to_le_bytes());
    fpstate[xstate_size..].copy_from_slice(&FP_XSTATE_MAGIC2.to_le_bytes());

    // Prepare handler entry registers (preserving TLS fs_base/gs_base and ds/es).
    let mut handler_regs = *regs;
    handler_regs.rdi = info.signo as u64;
    handler_regs.rsi = siginfo_addr;
    handler_regs.rdx = ucontext_addr;
    handler_regs.rax = 0;
    handler_regs.rip = action.handler;
    handler_regs.rsp = frame_sp;
    handler_regs.orig_rax = u64::MAX;
    handler_regs.cs = USER_CS;
    handler_regs.ss = USER_DS;
    handler_regs.eflags = eflags::sanitize_for_sigreturn(regs.eflags, regs.eflags)
        & !(eflags::DF | eflags::TF | eflags::RF);

    Ok(BuiltSignalFrame {
        frame_sp,
        ucontext_addr,
        siginfo_addr,
        fpstate_addr,
        bytes,
        handler_regs,
        handler_fp: FpState::default_user(),
    })
}

/// Parse a Linux x86-64 `rt_sigframe` starting at `ucontext_addr` (`%rsp` at
/// `SYS_RT_SIGRETURN` entry, immediately after the handler's `ret` popped `pretcode`).
///
/// `frame_bytes` must contain the guest stack bytes beginning at `ucontext_addr`
/// through at least the end of the referenced `_fpstate` (when `uc_mcontext.fpstate != 0`).
/// If a guest relocated `uc_mcontext.fpstate` outside the contiguous frame slice,
/// read the `ucontext` and `_fpstate` regions separately and call [`parse_rt_sigframe_split`].
pub fn parse_rt_sigframe(
    current_regs: &Regs,
    ucontext_addr: u64,
    frame_bytes: &[u8],
) -> Result<RestoredSignalState<Regs, FpState>, SignalFrameError> {
    if frame_bytes.len() < UContext::SIZE {
        return Err(SignalFrameError::BufferTooSmall {
            expected: UContext::SIZE,
            actual: frame_bytes.len(),
        });
    }

    let uc_arr: &[u8; UContext::SIZE] = frame_bytes[..UContext::SIZE].try_into().unwrap();
    let uc = UContext::from_le_bytes(uc_arr);
    let fpstate_ptr = uc.uc_mcontext.fpstate;

    let fp_slice = if fpstate_ptr == 0 {
        None
    } else {
        if !is_guest_user_addr(fpstate_ptr) {
            return Err(SignalFrameError::InvalidAddress(fpstate_ptr));
        }
        if !fpstate_ptr.is_multiple_of(16) {
            return Err(SignalFrameError::Misaligned {
                addr: fpstate_ptr,
                align: 16,
            });
        }
        let fp_off_u64 = fpstate_ptr
            .checked_sub(ucontext_addr)
            .ok_or(SignalFrameError::InvalidFpState)?;
        let fp_off = usize::try_from(fp_off_u64).map_err(|_| SignalFrameError::InvalidFpState)?;
        if fp_off
            .checked_add(FpState::FXSAVE_SIZE)
            .is_none_or(|end| end > frame_bytes.len())
        {
            return Err(SignalFrameError::InvalidFpState);
        }
        Some(&frame_bytes[fp_off..])
    };

    parse_rt_sigframe_split(current_regs, &frame_bytes[..UContext::SIZE], fp_slice)
}

/// Parse a Linux x86-64 `rt_sigframe` from separate `ucontext` and optional `_fpstate` slices.
///
/// Strictly validates canonical guest-user addresses (`< X86_64_LAYOUT.guest_max_addr`)
/// for `rip`/`rsp`, sanitizes `eflags` via [`eflags::FIX_EFLAGS`] (preserving `IF` and
/// never allowing `IOPL`, `VM`, `VIF`, `VIP`, `NT`, or reserved bits), enforces CPL=3
/// (`cs = USER_CS`, `ss = USER_DS`), sets `orig_rax = u64::MAX`, validates
/// `_fpx_sw_bytes`, `XstateHeader` (512..576), and trailing `FP_XSTATE_MAGIC2` when
/// present, sanitizes `mxcsr` without trusting untrusted guest `mxcsr_mask`, and strips
/// uncatchable signals (`SIGKILL`/`SIGSTOP`) from `sigmask`.
pub fn parse_rt_sigframe_split(
    current_regs: &Regs,
    ucontext_bytes: &[u8],
    fpstate_bytes: Option<&[u8]>,
) -> Result<RestoredSignalState<Regs, FpState>, SignalFrameError> {
    if ucontext_bytes.len() < UContext::SIZE {
        return Err(SignalFrameError::BufferTooSmall {
            expected: UContext::SIZE,
            actual: ucontext_bytes.len(),
        });
    }

    let uc_arr: &[u8; UContext::SIZE] = ucontext_bytes[..UContext::SIZE].try_into().unwrap();
    let uc = UContext::from_le_bytes(uc_arr);
    let mc = &uc.uc_mcontext;

    if !is_guest_user_addr(mc.rip) {
        return Err(SignalFrameError::InvalidAddress(mc.rip));
    }
    if !is_guest_user_addr(mc.rsp) {
        return Err(SignalFrameError::InvalidAddress(mc.rsp));
    }

    // Preserve TLS bases and segment registers not stored in sigcontext.
    let mut restored = *current_regs;
    restored.r8 = mc.r8;
    restored.r9 = mc.r9;
    restored.r10 = mc.r10;
    restored.r11 = mc.r11;
    restored.r12 = mc.r12;
    restored.r13 = mc.r13;
    restored.r14 = mc.r14;
    restored.r15 = mc.r15;
    restored.rdi = mc.rdi;
    restored.rsi = mc.rsi;
    restored.rbp = mc.rbp;
    restored.rbx = mc.rbx;
    restored.rdx = mc.rdx;
    restored.rax = mc.rax;
    restored.rcx = mc.rcx;
    restored.rsp = mc.rsp;
    restored.rip = mc.rip;
    restored.eflags = eflags::sanitize_for_sigreturn(current_regs.eflags, mc.eflags);
    // Strictly enforce CPL=3 standard 64-bit user selectors.
    restored.cs = USER_CS;
    restored.ss = USER_DS;
    restored.orig_rax = u64::MAX;

    let fp = match fpstate_bytes {
        None => FpState::default_user(),
        Some(fp_bytes) => parse_and_sanitize_fpstate(fp_bytes)?,
    };

    Ok(RestoredSignalState {
        regs: restored,
        fp,
        sigmask: uc.uc_sigmask.without_uncatchable(),
        altstack: uc.uc_stack,
    })
}

fn parse_and_sanitize_fpstate(fp_bytes: &[u8]) -> Result<FpState, SignalFrameError> {
    if fp_bytes.len() < FpState::FXSAVE_SIZE {
        return Err(SignalFrameError::InvalidFpState);
    }

    let sw_arr: &[u8; FpxSwBytes::SIZE] = fp_bytes[FP_SW_FRAME_OFFSET..FpState::FXSAVE_SIZE]
        .try_into()
        .unwrap();
    let sw = FpxSwBytes::from_le_bytes(sw_arr);
    let mut restore = XFEATURE_MASK_FPSSE;
    if sw.magic1 == FP_XSTATE_MAGIC1 {
        let xstate_size = sw.xstate_size as usize;
        let extended_size = sw.extended_size as usize;
        if xstate_size < XSTATE_MIN_SIZE {
            return Err(SignalFrameError::InvalidFpState);
        }
        let expected_ext = xstate_size
            .checked_add(FP_XSTATE_MAGIC2_SIZE)
            .ok_or(SignalFrameError::InvalidFpState)?;
        if extended_size != expected_ext || extended_size > fp_bytes.len() {
            return Err(SignalFrameError::InvalidFpState);
        }
        let hdr_arr: &[u8; XstateHeader::SIZE] = fp_bytes[FpState::FXSAVE_SIZE..XSTATE_MIN_SIZE]
            .try_into()
            .unwrap();
        let hdr = XstateHeader::from_le_bytes(hdr_arr);
        if hdr.xcomp_bv != 0 || hdr.reserved != [0; 6] {
            return Err(SignalFrameError::InvalidFpState);
        }
        let magic2 = read_u32_le(fp_bytes, xstate_size);
        if magic2 != FP_XSTATE_MAGIC2 {
            return Err(SignalFrameError::InvalidFpState);
        }
        // XRSTOR initialises a component whose `xstate_bv` bit the handler cleared.
        restore = hdr.xfeatures & sw.xfeatures;
    } else if sw.magic1 != 0 {
        return Err(SignalFrameError::InvalidFpState);
    }

    let fx_arr: &[u8; FpState::FXSAVE_SIZE] = fp_bytes[..FpState::FXSAVE_SIZE].try_into().unwrap();
    let mut fp = FpState::from_le_bytes(fx_arr);
    if restore & XFEATURE_MASK_FP == 0 {
        let init = FpState::default_user();
        (fp.fcw, fp.fsw, fp.ftw, fp.fop) = (init.fcw, 0, 0, 0);
        (fp.rip, fp.rdp, fp.st_space) = (0, 0, init.st_space);
    }
    if restore & XFEATURE_MASK_SSE == 0 {
        fp.xmm_space = [[0; 2]; 16];
    }
    // Keep hardware- and software-reserved areas zero for deterministic snapshot bytes.
    fp._reserved = [0; 12];
    fp.sw_reserved = [0; 12];
    fp.sanitize_mxcsr();
    Ok(fp)
}

/// A standard-format XSAVE image of `size` bytes (at least [`XSTATE_MIN_SIZE`]) for
/// `Platform::set_fp_state`: x87 and SSE from `fx`, every other component from `ext` (an
/// image of the same layout) or in its initial configuration when `ext` is `None`.
pub fn xsave_image(fx: &FpState, ext: Option<&[u8]>, size: usize) -> Vec<u8> {
    let mut out = vec![0u8; size.max(XSTATE_MIN_SIZE)];
    let mut xstate_bv = XFEATURE_MASK_FPSSE;
    if let Some(ext) = ext.filter(|e| e.len() >= XSTATE_MIN_SIZE) {
        let end = ext.len().min(out.len());
        out[XSTATE_MIN_SIZE..end].copy_from_slice(&ext[XSTATE_MIN_SIZE..end]);
        xstate_bv |= read_u64_le(ext, XSAVE_XSTATE_BV_OFFSET);
    }
    out[..FXSAVE_REGS_SIZE].copy_from_slice(&fx.to_le_bytes()[..FXSAVE_REGS_SIZE]);
    out[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
        .copy_from_slice(&xstate_bv.to_le_bytes());
    out
}

/// The XSAVE image `rt_sigreturn` loads for a guest `_fpstate` (`fpstate`, `None` when
/// `uc_mcontext.fpstate` is null) that [`parse_rt_sigframe_split`] accepted and reduced to
/// `fx`, on a platform whose FP state has `layout`.
///
/// As Linux does: an `_fpstate` without `FP_XSTATE_MAGIC1`, or one larger than this
/// host's (`xstate_size > layout.size`, a frame from a host with more state), restores
/// x87 and SSE only and initialises the rest; otherwise the components named by both the
/// frame's `xstate_bv` and its `_fpx_sw_bytes.xfeatures` are restored and the rest
/// initialised. Bits `layout.feature_mask` lacks are dropped rather than faulting.
/// Two differences from Linux, neither visible to a well-formed frame: x87 and SSE whose
/// header bits are clear are initialised even on the x87/SSE-only path, and the part of
/// a component past a smaller frame's `xstate_size` loads as zero rather than from the
/// bytes after the frame.
pub fn xsave_image_from_sigframe(
    fpstate: Option<&[u8]>,
    fx: &FpState,
    layout: FpStateLayout,
) -> Vec<u8> {
    let size = layout.size as usize;
    let frame = fpstate
        .filter(|f| f.len() >= XSTATE_MIN_SIZE)
        .and_then(|f| {
            let sw_arr: &[u8; FpxSwBytes::SIZE] = f[FP_SW_FRAME_OFFSET..FpState::FXSAVE_SIZE]
                .try_into()
                .unwrap();
            let sw = FpxSwBytes::from_le_bytes(sw_arr);
            let xstate_size = sw.xstate_size as usize;
            (sw.magic1 == FP_XSTATE_MAGIC1
                && (XSTATE_MIN_SIZE..=size.min(f.len())).contains(&xstate_size))
            .then(|| (&f[..xstate_size], sw.xfeatures & layout.feature_mask))
        });
    let mut out = xsave_image(fx, frame.map(|(f, _)| f), size);
    if let Some((f, restore)) = frame {
        let xstate_bv = read_u64_le(f, XSAVE_XSTATE_BV_OFFSET) & restore | XFEATURE_MASK_FPSSE;
        out[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
            .copy_from_slice(&xstate_bv.to_le_bytes());
    }
    out
}

fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn read_u64_le(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

/// Linux x86-64 (`arch/x86/include/uapi/asm/unistd_64.h`) syscall numbers.
///
/// Covers all core syscalls shared with [`crate::arm64::syscall`] plus the
/// legacy x86-64 syscalls (`open`, `stat`, `lstat`, `poll`, `access`, `pipe`,
/// `select`, `dup2`, `pause`, `alarm`, `fork`, `vfork`, `rename`, `mkdir`,
/// `rmdir`, `creat`, `link`, `unlink`, `symlink`, `readlink`, `chmod`, `chown`,
/// `lchown`, `time`, `utime`, `utimes`, `arch_prctl`, `epoll_create`,
/// `epoll_wait`, `getdents`, etc.) omitted on arm64.
pub mod syscall {
    pub const SYS_READ: u64 = 0;
    pub const SYS_WRITE: u64 = 1;
    pub const SYS_OPEN: u64 = 2;
    pub const SYS_CLOSE: u64 = 3;
    pub const SYS_STAT: u64 = 4;
    pub const SYS_FSTAT: u64 = 5;
    pub const SYS_LSTAT: u64 = 6;
    pub const SYS_POLL: u64 = 7;
    pub const SYS_LSEEK: u64 = 8;
    pub const SYS_MMAP: u64 = 9;
    pub const SYS_MPROTECT: u64 = 10;
    pub const SYS_MUNMAP: u64 = 11;
    pub const SYS_BRK: u64 = 12;
    pub const SYS_RT_SIGACTION: u64 = 13;
    pub const SYS_RT_SIGPROCMASK: u64 = 14;
    pub const SYS_RT_SIGRETURN: u64 = 15;
    pub const SYS_IOCTL: u64 = 16;
    pub const SYS_PREAD64: u64 = 17;
    pub const SYS_PWRITE64: u64 = 18;
    pub const SYS_READV: u64 = 19;
    pub const SYS_WRITEV: u64 = 20;
    pub const SYS_ACCESS: u64 = 21;
    pub const SYS_PIPE: u64 = 22;
    pub const SYS_SELECT: u64 = 23;
    pub const SYS_SCHED_YIELD: u64 = 24;
    pub const SYS_MREMAP: u64 = 25;
    pub const SYS_MSYNC: u64 = 26;
    pub const SYS_MINCORE: u64 = 27;
    pub const SYS_MADVISE: u64 = 28;
    pub const SYS_DUP: u64 = 32;
    pub const SYS_DUP2: u64 = 33;
    pub const SYS_PAUSE: u64 = 34;
    pub const SYS_NANOSLEEP: u64 = 35;
    pub const SYS_GETITIMER: u64 = 36;
    pub const SYS_ALARM: u64 = 37;
    pub const SYS_SETITIMER: u64 = 38;
    pub const SYS_GETPID: u64 = 39;
    pub const SYS_SENDFILE: u64 = 40;
    pub const SYS_SOCKET: u64 = 41;
    pub const SYS_CONNECT: u64 = 42;
    pub const SYS_ACCEPT: u64 = 43;
    pub const SYS_SENDTO: u64 = 44;
    pub const SYS_RECVFROM: u64 = 45;
    pub const SYS_SENDMSG: u64 = 46;
    pub const SYS_RECVMSG: u64 = 47;
    pub const SYS_SHUTDOWN: u64 = 48;
    pub const SYS_BIND: u64 = 49;
    pub const SYS_LISTEN: u64 = 50;
    pub const SYS_GETSOCKNAME: u64 = 51;
    pub const SYS_GETPEERNAME: u64 = 52;
    pub const SYS_SOCKETPAIR: u64 = 53;
    pub const SYS_SETSOCKOPT: u64 = 54;
    pub const SYS_GETSOCKOPT: u64 = 55;
    pub const SYS_CLONE: u64 = 56;
    pub const SYS_FORK: u64 = 57;
    pub const SYS_VFORK: u64 = 58;
    pub const SYS_EXECVE: u64 = 59;
    pub const SYS_EXIT: u64 = 60;
    pub const SYS_WAIT4: u64 = 61;
    pub const SYS_KILL: u64 = 62;
    pub const SYS_UNAME: u64 = 63;
    pub const SYS_FCNTL: u64 = 72;
    pub const SYS_FLOCK: u64 = 73;
    pub const SYS_FSYNC: u64 = 74;
    pub const SYS_FDATASYNC: u64 = 75;
    pub const SYS_TRUNCATE: u64 = 76;
    pub const SYS_FTRUNCATE: u64 = 77;
    pub const SYS_GETDENTS: u64 = 78;
    pub const SYS_GETCWD: u64 = 79;
    pub const SYS_CHDIR: u64 = 80;
    pub const SYS_FCHDIR: u64 = 81;
    pub const SYS_RENAME: u64 = 82;
    pub const SYS_MKDIR: u64 = 83;
    pub const SYS_RMDIR: u64 = 84;
    pub const SYS_CREAT: u64 = 85;
    pub const SYS_LINK: u64 = 86;
    pub const SYS_UNLINK: u64 = 87;
    pub const SYS_SYMLINK: u64 = 88;
    pub const SYS_READLINK: u64 = 89;
    pub const SYS_CHMOD: u64 = 90;
    pub const SYS_FCHMOD: u64 = 91;
    pub const SYS_CHOWN: u64 = 92;
    pub const SYS_FCHOWN: u64 = 93;
    pub const SYS_LCHOWN: u64 = 94;
    pub const SYS_UMASK: u64 = 95;
    pub const SYS_GETTIMEOFDAY: u64 = 96;
    pub const SYS_GETRLIMIT: u64 = 97;
    pub const SYS_GETRUSAGE: u64 = 98;
    pub const SYS_SYSINFO: u64 = 99;
    pub const SYS_TIMES: u64 = 100;
    pub const SYS_PTRACE: u64 = 101;
    pub const SYS_GETUID: u64 = 102;
    pub const SYS_GETGID: u64 = 104;
    pub const SYS_SETUID: u64 = 105;
    pub const SYS_SETGID: u64 = 106;
    pub const SYS_GETEUID: u64 = 107;
    pub const SYS_GETEGID: u64 = 108;
    pub const SYS_SETPGID: u64 = 109;
    pub const SYS_GETPPID: u64 = 110;
    pub const SYS_GETPGRP: u64 = 111;
    pub const SYS_SETSID: u64 = 112;
    pub const SYS_GETGROUPS: u64 = 115;
    pub const SYS_SETGROUPS: u64 = 116;
    pub const SYS_SETRESUID: u64 = 117;
    pub const SYS_GETRESUID: u64 = 118;
    pub const SYS_SETRESGID: u64 = 119;
    pub const SYS_GETRESGID: u64 = 120;
    pub const SYS_GETPGID: u64 = 121;
    pub const SYS_GETSID: u64 = 124;
    pub const SYS_CAPGET: u64 = 125;
    pub const SYS_CAPSET: u64 = 126;
    pub const SYS_RT_SIGPENDING: u64 = 127;
    pub const SYS_RT_SIGTIMEDWAIT: u64 = 128;
    pub const SYS_RT_SIGQUEUEINFO: u64 = 129;
    pub const SYS_RT_SIGSUSPEND: u64 = 130;
    pub const SYS_SIGALTSTACK: u64 = 131;
    pub const SYS_UTIME: u64 = 132;
    pub const SYS_MKNOD: u64 = 133;
    pub const SYS_STATFS: u64 = 137;
    pub const SYS_FSTATFS: u64 = 138;
    pub const SYS_GETPRIORITY: u64 = 140;
    pub const SYS_SETPRIORITY: u64 = 141;
    pub const SYS_SCHED_GETPARAM: u64 = 143;
    pub const SYS_SCHED_GETSCHEDULER: u64 = 145;
    pub const SYS_PRCTL: u64 = 157;
    pub const SYS_ARCH_PRCTL: u64 = 158;
    pub const SYS_SETRLIMIT: u64 = 160;
    pub const SYS_GETTID: u64 = 186;
    pub const SYS_SETXATTR: u64 = 188;
    pub const SYS_LSETXATTR: u64 = 189;
    pub const SYS_FSETXATTR: u64 = 190;
    pub const SYS_GETXATTR: u64 = 191;
    pub const SYS_LGETXATTR: u64 = 192;
    pub const SYS_FGETXATTR: u64 = 193;
    pub const SYS_LISTXATTR: u64 = 194;
    pub const SYS_LLISTXATTR: u64 = 195;
    pub const SYS_FLISTXATTR: u64 = 196;
    pub const SYS_REMOVEXATTR: u64 = 197;
    pub const SYS_LREMOVEXATTR: u64 = 198;
    pub const SYS_FREMOVEXATTR: u64 = 199;
    pub const SYS_TKILL: u64 = 200;
    pub const SYS_TIME: u64 = 201;
    pub const SYS_FUTEX: u64 = 202;
    pub const SYS_SCHED_SETAFFINITY: u64 = 203;
    pub const SYS_SCHED_GETAFFINITY: u64 = 204;
    pub const SYS_EPOLL_CREATE: u64 = 213;
    pub const SYS_GETDENTS64: u64 = 217;
    pub const SYS_SET_TID_ADDRESS: u64 = 218;
    pub const SYS_RESTART_SYSCALL: u64 = 219;
    pub const SYS_FADVISE64: u64 = 221;
    pub const SYS_CLOCK_SETTIME: u64 = 227;
    pub const SYS_CLOCK_GETTIME: u64 = 228;
    pub const SYS_CLOCK_GETRES: u64 = 229;
    pub const SYS_CLOCK_NANOSLEEP: u64 = 230;
    pub const SYS_EXIT_GROUP: u64 = 231;
    pub const SYS_EPOLL_WAIT: u64 = 232;
    pub const SYS_EPOLL_CTL: u64 = 233;
    pub const SYS_TGKILL: u64 = 234;
    pub const SYS_UTIMES: u64 = 235;
    pub const SYS_WAITID: u64 = 247;
    pub const SYS_OPENAT: u64 = 257;
    pub const SYS_MKDIRAT: u64 = 258;
    pub const SYS_MKNODAT: u64 = 259;
    pub const SYS_FCHOWNAT: u64 = 260;
    pub const SYS_NEWFSTATAT: u64 = 262;
    pub const SYS_UNLINKAT: u64 = 263;
    pub const SYS_RENAMEAT: u64 = 264;
    pub const SYS_LINKAT: u64 = 265;
    pub const SYS_SYMLINKAT: u64 = 266;
    pub const SYS_READLINKAT: u64 = 267;
    pub const SYS_FCHMODAT: u64 = 268;
    pub const SYS_FACCESSAT: u64 = 269;
    pub const SYS_PSELECT6: u64 = 270;
    pub const SYS_PPOLL: u64 = 271;
    pub const SYS_UNSHARE: u64 = 272;
    pub const SYS_SET_ROBUST_LIST: u64 = 273;
    pub const SYS_GET_ROBUST_LIST: u64 = 274;
    pub const SYS_SPLICE: u64 = 275;
    pub const SYS_TEE: u64 = 276;
    pub const SYS_VMSPLICE: u64 = 278;
    pub const SYS_UTIMENSAT: u64 = 280;
    pub const SYS_EPOLL_PWAIT: u64 = 281;
    pub const SYS_SIGNALFD: u64 = 282;
    pub const SYS_EVENTFD: u64 = 284;
    pub const SYS_ACCEPT4: u64 = 288;
    pub const SYS_SIGNALFD4: u64 = 289;
    pub const SYS_EVENTFD2: u64 = 290;
    pub const SYS_EPOLL_CREATE1: u64 = 291;
    pub const SYS_DUP3: u64 = 292;
    pub const SYS_PIPE2: u64 = 293;
    pub const SYS_PREADV: u64 = 295;
    pub const SYS_PWRITEV: u64 = 296;
    pub const SYS_RECVMMSG: u64 = 299;
    pub const SYS_PRLIMIT64: u64 = 302;
    pub const SYS_SENDMMSG: u64 = 307;
    pub const SYS_GETCPU: u64 = 309;
    pub const SYS_RENAMEAT2: u64 = 316;
    pub const SYS_GETRANDOM: u64 = 318;
    pub const SYS_MEMFD_CREATE: u64 = 319;
    pub const SYS_EXECVEAT: u64 = 322;
    pub const SYS_MEMBARRIER: u64 = 324;
    pub const SYS_COPY_FILE_RANGE: u64 = 326;
    pub const SYS_STATX: u64 = 332;
    pub const SYS_RSEQ: u64 = 334;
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
    fn x86_64_guest_view_strips_privileged_and_unmanaged_bits_and_preserves_isa() {
        // Synthetic host with both Ring-3 ISA features (SSE2, AVX, AVX2, AVX-512,
        // SHA, AES, FSGSBASE, RDTSCP) and privileged/hypervisor/unmanaged bits
        // (VMX, SMX, X2APIC, HYPERVISOR, APIC, MTRR, PAT, SGX, SMEP, SMAP, INVPCID,
        // MPX, UMIP, PKU, OSPKE, PKS, LA57, AMX, MD_CLEAR, IBRS/STIBP/SSBD, SVM).
        let host = CpuFeatures {
            vendor_id: *b"GenuineIntel",
            leaf1_ecx: cpuid_guest::LEAF1_ECX
                | (1 << 5)  // VMX
                | (1 << 6)  // SMX
                | (1 << 21) // X2APIC
                | (1 << 31), // HYPERVISOR
            leaf1_edx: cpuid_guest::LEAF1_EDX
                | (1 << 9)  // APIC
                | (1 << 12) // MTRR
                | (1 << 16), // PAT
            leaf7_ebx: cpuid_guest::LEAF7_EBX
                | (1 << 2)  // SGX
                | (1 << 7)  // SMEP
                | (1 << 10) // INVPCID
                | (1 << 14) // MPX
                | (1 << 20), // SMAP
            leaf7_ecx: cpuid_guest::LEAF7_ECX
                | (1 << 2)  // UMIP
                | (1 << 3)  // PKU
                | (1 << 4)  // OSPKE
                | (1 << 16) // LA57
                | (1 << 31), // PKS
            leaf7_edx: cpuid_guest::LEAF7_EDX
                | (1 << 10) // MD_CLEAR
                | (1 << 22) // AMX_BF16
                | (1 << 24) // AMX_TILE
                | (1 << 25) // AMX_INT8
                | (1 << 26) // IBRS/IBPB
                | (1 << 27) // STIBP
                | (1 << 31), // SSBD
            leaf7_1_eax: cpuid_guest::LEAF7_1_EAX | (1 << 21), // AMX_FP16
            ext_leaf1_ecx: cpuid_guest::EXT_LEAF1_ECX | (1 << 2), // SVM
            ext_leaf1_edx: cpuid_guest::EXT_LEAF1_EDX | (1 << 26), // PDPE1GB
            phys_addr_bits: 46,
            virt_addr_bits: 48,
            clflush_size: 8,
            _pad: 0xaa,
            xcr0: cpuid_guest::XCR0 | (1 << 9) | (1 << 17) | (1 << 18), // PKRU + AMX XTILE
            reserved: [0x1111_2222, 0x3333_4444],
        };

        let view = host.guest_view();
        // Zeroes vendor_id, _pad, and reserved for deterministic padding-free hashing.
        assert_eq!(view.vendor_id, [0; 12]);
        assert_eq!(view._pad, 0);
        assert_eq!(view.reserved, [0; 2]);

        // Preserves allowed Ring-3 ISA bits and strips everything outside cpuid_guest.
        assert_eq!(view.leaf1_ecx, cpuid_guest::LEAF1_ECX);
        assert_eq!(view.leaf1_edx, cpuid_guest::LEAF1_EDX);
        assert_eq!(view.leaf7_ebx, cpuid_guest::LEAF7_EBX);
        assert_eq!(view.leaf7_ecx, cpuid_guest::LEAF7_ECX);
        assert_eq!(view.leaf7_edx, cpuid_guest::LEAF7_EDX);
        assert_eq!(view.leaf7_1_eax, cpuid_guest::LEAF7_1_EAX);
        assert_eq!(view.ext_leaf1_ecx, cpuid_guest::EXT_LEAF1_ECX);
        assert_eq!(view.ext_leaf1_edx, cpuid_guest::EXT_LEAF1_EDX);
        assert_eq!(view.xcr0, cpuid_guest::XCR0);

        // Specifically verify stripped bits are clear.
        assert_eq!(
            view.leaf1_ecx & ((1 << 5) | (1 << 6) | (1 << 21) | (1 << 31)),
            0
        );
        assert_eq!(
            view.leaf7_ebx & ((1 << 2) | (1 << 7) | (1 << 10) | (1 << 14) | (1 << 20)),
            0
        );
        assert_eq!(
            view.leaf7_ecx & ((1 << 2) | (1 << 3) | (1 << 4) | (1 << 16) | (1 << 31)),
            0
        );
        assert_eq!(
            view.leaf7_edx & ((1 << 10) | (1 << 22) | (1 << 24) | (1 << 25) | (1 << 26)),
            0
        );
        assert_eq!(view.ext_leaf1_ecx & (1 << 2), 0);

        // Preserves SSE2, AVX2, AVX-512F, and geometry.
        assert_ne!(view.leaf1_edx & (1 << 26), 0); // SSE2
        assert_ne!(view.leaf7_ebx & (1 << 5), 0); // AVX2
        assert_ne!(view.leaf7_ebx & (1 << 16), 0); // AVX512F
        assert_eq!(view.phys_addr_bits, 46);
        assert_eq!(view.virt_addr_bits, 48);
        assert_eq!(view.clflush_size, 8);

        // Idempotence and superset invariant.
        assert_eq!(view.guest_view(), view);
        assert!(host.is_superset_of(&view));

        // Another host differing only in vendor_id and hidden bits satisfies `view`.
        let mut peer = host;
        peer.vendor_id = *b"AuthenticAMD";
        peer.leaf1_ecx &= !((1 << 5) | (1 << 31));
        peer.leaf7_ecx &= !((1 << 3) | (1 << 4));
        peer.reserved = [0; 2];
        assert!(peer.is_superset_of(&view));
        assert_eq!(peer.guest_view(), view);

        // Missing a visible ISA bit or mismatched clflush_size fails `is_superset_of`.
        let mut weaker = peer;
        weaker.leaf7_ebx &= !(1 << 5); // drop AVX2
        assert!(!weaker.is_superset_of(&view));
        let mut diff_clflush = peer;
        diff_clflush.clflush_size = 16;
        assert!(!diff_clflush.is_superset_of(&view));
    }

    #[test]
    fn x86_64_guest_view_enforces_xcr0_architectural_consistency() {
        // Without OSXSAVE, xcr0 must be cleared to 0.
        let no_osxsave = CpuFeatures {
            leaf1_ecx: cpuid_guest::LEAF1_ECX & !cpuid_guest::LEAF1_ECX_OSXSAVE,
            xcr0: cpuid_guest::XCR0,
            ..CpuFeatures::default()
        };
        let v = no_osxsave.guest_view();
        assert_eq!(v.xcr0, 0);
        assert_eq!(v.guest_view(), v);
        assert!(no_osxsave.is_superset_of(&v));

        // Without AVX in leaf1_ecx, YMM and AVX-512 bits are cleared from xcr0, leaving FPSSE.
        let no_avx = CpuFeatures {
            leaf1_ecx: cpuid_guest::LEAF1_ECX_OSXSAVE,
            xcr0: cpuid_guest::XCR0,
            ..CpuFeatures::default()
        };
        let v = no_avx.guest_view();
        assert_eq!(v.xcr0, XFEATURE_MASK_FPSSE);
        assert_eq!(v.guest_view(), v);
        assert!(no_avx.is_superset_of(&v));

        // Without YMM in xcr0, AVX-512 bits are cleared even if AVX is set in leaf1_ecx.
        let no_ymm = CpuFeatures {
            leaf1_ecx: cpuid_guest::LEAF1_ECX_OSXSAVE | cpuid_guest::LEAF1_ECX_AVX,
            xcr0: XFEATURE_MASK_FPSSE | XFEATURE_MASK_AVX512,
            ..CpuFeatures::default()
        };
        let v = no_ymm.guest_view();
        assert_eq!(v.xcr0, XFEATURE_MASK_FPSSE);
        assert_eq!(v.guest_view(), v);
        assert!(no_ymm.is_superset_of(&v));

        // Partial AVX-512 bits (missing HI16_ZMM) are cleared, leaving FPSSE | YMM.
        let partial_avx512 = CpuFeatures {
            leaf1_ecx: cpuid_guest::LEAF1_ECX_OSXSAVE | cpuid_guest::LEAF1_ECX_AVX,
            xcr0: XFEATURE_MASK_FPSSE
                | XFEATURE_MASK_YMM
                | XFEATURE_MASK_OPMASK
                | XFEATURE_MASK_ZMM_HI256,
            ..CpuFeatures::default()
        };
        let v = partial_avx512.guest_view();
        assert_eq!(v.xcr0, XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM);
        assert_eq!(v.guest_view(), v);
        assert!(partial_avx512.is_superset_of(&v));

        // All-ones input is deterministic, idempotent, and satisfied by itself.
        let all_ones = CpuFeatures {
            vendor_id: [0xff; 12],
            leaf1_ecx: u32::MAX,
            leaf1_edx: u32::MAX,
            leaf7_ebx: u32::MAX,
            leaf7_ecx: u32::MAX,
            leaf7_edx: u32::MAX,
            leaf7_1_eax: u32::MAX,
            ext_leaf1_ecx: u32::MAX,
            ext_leaf1_edx: u32::MAX,
            phys_addr_bits: 52,
            virt_addr_bits: 57,
            clflush_size: 8,
            _pad: 0xff,
            xcr0: u64::MAX,
            reserved: [u64::MAX; 2],
        };
        let v = all_ones.guest_view();
        assert_eq!(v.guest_view(), v);
        assert!(all_ones.is_superset_of(&v));
        // AVX512_IFMA (leaf 7.0 EBX bit 21) is preserved when AVX-512 is active.
        assert_ne!(v.leaf7_ebx & (1 << 21), 0);

        // Clearing OSXSAVE sweeps dependent AVX and AVX-512 CPUID bits as well as XCR0.
        let mut no_osx = all_ones;
        no_osx.leaf1_ecx &= !cpuid_guest::LEAF1_ECX_OSXSAVE;
        let v_no_osx = no_osx.guest_view();
        assert_eq!(v_no_osx.xcr0, 0);
        assert_eq!(v_no_osx.leaf1_ecx & (1 << 28), 0); // AVX
        assert_eq!(v_no_osx.leaf7_ebx & ((1 << 5) | (1 << 16) | (1 << 21)), 0); // AVX2, AVX512F, AVX512_IFMA
        assert_eq!(v_no_osx.guest_view(), v_no_osx);
        assert!(no_osx.is_superset_of(&v_no_osx));

        // Partial AVX-512 XCR0 sweeps AVX-512 CPUID bits (including AVX512_IFMA) while keeping AVX/AVX2.
        let mut no_512 = all_ones;
        no_512.xcr0 = XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM;
        let v_no_512 = no_512.guest_view();
        assert_eq!(v_no_512.xcr0, XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM);
        assert_ne!(v_no_512.leaf7_ebx & (1 << 5), 0); // AVX2 kept
        assert_eq!(v_no_512.leaf7_ebx & ((1 << 16) | (1 << 21)), 0); // AVX512F, AVX512_IFMA cleared
        assert_eq!(v_no_512.guest_view(), v_no_512);
        assert!(no_512.is_superset_of(&v_no_512));
    }

    #[test]
    fn x86_64_syscall_numbers_match_linux_abi_and_are_unique() {
        use std::collections::HashMap;
        use syscall::*;

        // Full x86-64 syscall table against Linux `arch/x86/include/uapi/asm/unistd_64.h`.
        let table: &[(&str, u64, u64)] = &[
            ("SYS_READ", SYS_READ, 0),
            ("SYS_WRITE", SYS_WRITE, 1),
            ("SYS_OPEN", SYS_OPEN, 2),
            ("SYS_CLOSE", SYS_CLOSE, 3),
            ("SYS_STAT", SYS_STAT, 4),
            ("SYS_FSTAT", SYS_FSTAT, 5),
            ("SYS_LSTAT", SYS_LSTAT, 6),
            ("SYS_POLL", SYS_POLL, 7),
            ("SYS_LSEEK", SYS_LSEEK, 8),
            ("SYS_MMAP", SYS_MMAP, 9),
            ("SYS_MPROTECT", SYS_MPROTECT, 10),
            ("SYS_MUNMAP", SYS_MUNMAP, 11),
            ("SYS_BRK", SYS_BRK, 12),
            ("SYS_RT_SIGACTION", SYS_RT_SIGACTION, 13),
            ("SYS_RT_SIGPROCMASK", SYS_RT_SIGPROCMASK, 14),
            ("SYS_RT_SIGRETURN", SYS_RT_SIGRETURN, 15),
            ("SYS_IOCTL", SYS_IOCTL, 16),
            ("SYS_PREAD64", SYS_PREAD64, 17),
            ("SYS_PWRITE64", SYS_PWRITE64, 18),
            ("SYS_READV", SYS_READV, 19),
            ("SYS_WRITEV", SYS_WRITEV, 20),
            ("SYS_ACCESS", SYS_ACCESS, 21),
            ("SYS_PIPE", SYS_PIPE, 22),
            ("SYS_SELECT", SYS_SELECT, 23),
            ("SYS_SCHED_YIELD", SYS_SCHED_YIELD, 24),
            ("SYS_MREMAP", SYS_MREMAP, 25),
            ("SYS_MSYNC", SYS_MSYNC, 26),
            ("SYS_MINCORE", SYS_MINCORE, 27),
            ("SYS_MADVISE", SYS_MADVISE, 28),
            ("SYS_DUP", SYS_DUP, 32),
            ("SYS_DUP2", SYS_DUP2, 33),
            ("SYS_PAUSE", SYS_PAUSE, 34),
            ("SYS_NANOSLEEP", SYS_NANOSLEEP, 35),
            ("SYS_GETITIMER", SYS_GETITIMER, 36),
            ("SYS_ALARM", SYS_ALARM, 37),
            ("SYS_SETITIMER", SYS_SETITIMER, 38),
            ("SYS_GETPID", SYS_GETPID, 39),
            ("SYS_SENDFILE", SYS_SENDFILE, 40),
            ("SYS_SOCKET", SYS_SOCKET, 41),
            ("SYS_CONNECT", SYS_CONNECT, 42),
            ("SYS_ACCEPT", SYS_ACCEPT, 43),
            ("SYS_SENDTO", SYS_SENDTO, 44),
            ("SYS_RECVFROM", SYS_RECVFROM, 45),
            ("SYS_SENDMSG", SYS_SENDMSG, 46),
            ("SYS_RECVMSG", SYS_RECVMSG, 47),
            ("SYS_SHUTDOWN", SYS_SHUTDOWN, 48),
            ("SYS_BIND", SYS_BIND, 49),
            ("SYS_LISTEN", SYS_LISTEN, 50),
            ("SYS_GETSOCKNAME", SYS_GETSOCKNAME, 51),
            ("SYS_GETPEERNAME", SYS_GETPEERNAME, 52),
            ("SYS_SOCKETPAIR", SYS_SOCKETPAIR, 53),
            ("SYS_SETSOCKOPT", SYS_SETSOCKOPT, 54),
            ("SYS_GETSOCKOPT", SYS_GETSOCKOPT, 55),
            ("SYS_CLONE", SYS_CLONE, 56),
            ("SYS_FORK", SYS_FORK, 57),
            ("SYS_VFORK", SYS_VFORK, 58),
            ("SYS_EXECVE", SYS_EXECVE, 59),
            ("SYS_EXIT", SYS_EXIT, 60),
            ("SYS_WAIT4", SYS_WAIT4, 61),
            ("SYS_KILL", SYS_KILL, 62),
            ("SYS_UNAME", SYS_UNAME, 63),
            ("SYS_FCNTL", SYS_FCNTL, 72),
            ("SYS_FLOCK", SYS_FLOCK, 73),
            ("SYS_FSYNC", SYS_FSYNC, 74),
            ("SYS_FDATASYNC", SYS_FDATASYNC, 75),
            ("SYS_TRUNCATE", SYS_TRUNCATE, 76),
            ("SYS_FTRUNCATE", SYS_FTRUNCATE, 77),
            ("SYS_GETDENTS", SYS_GETDENTS, 78),
            ("SYS_GETCWD", SYS_GETCWD, 79),
            ("SYS_CHDIR", SYS_CHDIR, 80),
            ("SYS_FCHDIR", SYS_FCHDIR, 81),
            ("SYS_RENAME", SYS_RENAME, 82),
            ("SYS_MKDIR", SYS_MKDIR, 83),
            ("SYS_RMDIR", SYS_RMDIR, 84),
            ("SYS_CREAT", SYS_CREAT, 85),
            ("SYS_LINK", SYS_LINK, 86),
            ("SYS_UNLINK", SYS_UNLINK, 87),
            ("SYS_SYMLINK", SYS_SYMLINK, 88),
            ("SYS_READLINK", SYS_READLINK, 89),
            ("SYS_CHMOD", SYS_CHMOD, 90),
            ("SYS_FCHMOD", SYS_FCHMOD, 91),
            ("SYS_CHOWN", SYS_CHOWN, 92),
            ("SYS_FCHOWN", SYS_FCHOWN, 93),
            ("SYS_LCHOWN", SYS_LCHOWN, 94),
            ("SYS_UMASK", SYS_UMASK, 95),
            ("SYS_GETTIMEOFDAY", SYS_GETTIMEOFDAY, 96),
            ("SYS_GETRLIMIT", SYS_GETRLIMIT, 97),
            ("SYS_GETRUSAGE", SYS_GETRUSAGE, 98),
            ("SYS_SYSINFO", SYS_SYSINFO, 99),
            ("SYS_TIMES", SYS_TIMES, 100),
            ("SYS_PTRACE", SYS_PTRACE, 101),
            ("SYS_GETUID", SYS_GETUID, 102),
            ("SYS_GETGID", SYS_GETGID, 104),
            ("SYS_SETUID", SYS_SETUID, 105),
            ("SYS_SETGID", SYS_SETGID, 106),
            ("SYS_GETEUID", SYS_GETEUID, 107),
            ("SYS_GETEGID", SYS_GETEGID, 108),
            ("SYS_SETPGID", SYS_SETPGID, 109),
            ("SYS_GETPPID", SYS_GETPPID, 110),
            ("SYS_GETPGRP", SYS_GETPGRP, 111),
            ("SYS_SETSID", SYS_SETSID, 112),
            ("SYS_GETGROUPS", SYS_GETGROUPS, 115),
            ("SYS_SETGROUPS", SYS_SETGROUPS, 116),
            ("SYS_SETRESUID", SYS_SETRESUID, 117),
            ("SYS_GETRESUID", SYS_GETRESUID, 118),
            ("SYS_SETRESGID", SYS_SETRESGID, 119),
            ("SYS_GETRESGID", SYS_GETRESGID, 120),
            ("SYS_GETPGID", SYS_GETPGID, 121),
            ("SYS_GETSID", SYS_GETSID, 124),
            ("SYS_CAPGET", SYS_CAPGET, 125),
            ("SYS_CAPSET", SYS_CAPSET, 126),
            ("SYS_RT_SIGPENDING", SYS_RT_SIGPENDING, 127),
            ("SYS_RT_SIGTIMEDWAIT", SYS_RT_SIGTIMEDWAIT, 128),
            ("SYS_RT_SIGQUEUEINFO", SYS_RT_SIGQUEUEINFO, 129),
            ("SYS_RT_SIGSUSPEND", SYS_RT_SIGSUSPEND, 130),
            ("SYS_SIGALTSTACK", SYS_SIGALTSTACK, 131),
            ("SYS_UTIME", SYS_UTIME, 132),
            ("SYS_MKNOD", SYS_MKNOD, 133),
            ("SYS_STATFS", SYS_STATFS, 137),
            ("SYS_FSTATFS", SYS_FSTATFS, 138),
            ("SYS_GETPRIORITY", SYS_GETPRIORITY, 140),
            ("SYS_SETPRIORITY", SYS_SETPRIORITY, 141),
            ("SYS_SCHED_GETPARAM", SYS_SCHED_GETPARAM, 143),
            ("SYS_SCHED_GETSCHEDULER", SYS_SCHED_GETSCHEDULER, 145),
            ("SYS_PRCTL", SYS_PRCTL, 157),
            ("SYS_ARCH_PRCTL", SYS_ARCH_PRCTL, 158),
            ("SYS_SETRLIMIT", SYS_SETRLIMIT, 160),
            ("SYS_GETTID", SYS_GETTID, 186),
            ("SYS_SETXATTR", SYS_SETXATTR, 188),
            ("SYS_LSETXATTR", SYS_LSETXATTR, 189),
            ("SYS_FSETXATTR", SYS_FSETXATTR, 190),
            ("SYS_GETXATTR", SYS_GETXATTR, 191),
            ("SYS_LGETXATTR", SYS_LGETXATTR, 192),
            ("SYS_FGETXATTR", SYS_FGETXATTR, 193),
            ("SYS_LISTXATTR", SYS_LISTXATTR, 194),
            ("SYS_LLISTXATTR", SYS_LLISTXATTR, 195),
            ("SYS_FLISTXATTR", SYS_FLISTXATTR, 196),
            ("SYS_REMOVEXATTR", SYS_REMOVEXATTR, 197),
            ("SYS_LREMOVEXATTR", SYS_LREMOVEXATTR, 198),
            ("SYS_FREMOVEXATTR", SYS_FREMOVEXATTR, 199),
            ("SYS_TKILL", SYS_TKILL, 200),
            ("SYS_TIME", SYS_TIME, 201),
            ("SYS_FUTEX", SYS_FUTEX, 202),
            ("SYS_SCHED_SETAFFINITY", SYS_SCHED_SETAFFINITY, 203),
            ("SYS_SCHED_GETAFFINITY", SYS_SCHED_GETAFFINITY, 204),
            ("SYS_EPOLL_CREATE", SYS_EPOLL_CREATE, 213),
            ("SYS_GETDENTS64", SYS_GETDENTS64, 217),
            ("SYS_SET_TID_ADDRESS", SYS_SET_TID_ADDRESS, 218),
            ("SYS_RESTART_SYSCALL", SYS_RESTART_SYSCALL, 219),
            ("SYS_FADVISE64", SYS_FADVISE64, 221),
            ("SYS_CLOCK_SETTIME", SYS_CLOCK_SETTIME, 227),
            ("SYS_CLOCK_GETTIME", SYS_CLOCK_GETTIME, 228),
            ("SYS_CLOCK_GETRES", SYS_CLOCK_GETRES, 229),
            ("SYS_CLOCK_NANOSLEEP", SYS_CLOCK_NANOSLEEP, 230),
            ("SYS_EXIT_GROUP", SYS_EXIT_GROUP, 231),
            ("SYS_EPOLL_WAIT", SYS_EPOLL_WAIT, 232),
            ("SYS_EPOLL_CTL", SYS_EPOLL_CTL, 233),
            ("SYS_TGKILL", SYS_TGKILL, 234),
            ("SYS_UTIMES", SYS_UTIMES, 235),
            ("SYS_WAITID", SYS_WAITID, 247),
            ("SYS_OPENAT", SYS_OPENAT, 257),
            ("SYS_MKDIRAT", SYS_MKDIRAT, 258),
            ("SYS_MKNODAT", SYS_MKNODAT, 259),
            ("SYS_FCHOWNAT", SYS_FCHOWNAT, 260),
            ("SYS_NEWFSTATAT", SYS_NEWFSTATAT, 262),
            ("SYS_UNLINKAT", SYS_UNLINKAT, 263),
            ("SYS_RENAMEAT", SYS_RENAMEAT, 264),
            ("SYS_LINKAT", SYS_LINKAT, 265),
            ("SYS_SYMLINKAT", SYS_SYMLINKAT, 266),
            ("SYS_READLINKAT", SYS_READLINKAT, 267),
            ("SYS_FCHMODAT", SYS_FCHMODAT, 268),
            ("SYS_FACCESSAT", SYS_FACCESSAT, 269),
            ("SYS_PSELECT6", SYS_PSELECT6, 270),
            ("SYS_PPOLL", SYS_PPOLL, 271),
            ("SYS_UNSHARE", SYS_UNSHARE, 272),
            ("SYS_SET_ROBUST_LIST", SYS_SET_ROBUST_LIST, 273),
            ("SYS_GET_ROBUST_LIST", SYS_GET_ROBUST_LIST, 274),
            ("SYS_SPLICE", SYS_SPLICE, 275),
            ("SYS_TEE", SYS_TEE, 276),
            ("SYS_VMSPLICE", SYS_VMSPLICE, 278),
            ("SYS_UTIMENSAT", SYS_UTIMENSAT, 280),
            ("SYS_EPOLL_PWAIT", SYS_EPOLL_PWAIT, 281),
            ("SYS_SIGNALFD", SYS_SIGNALFD, 282),
            ("SYS_EVENTFD", SYS_EVENTFD, 284),
            ("SYS_ACCEPT4", SYS_ACCEPT4, 288),
            ("SYS_SIGNALFD4", SYS_SIGNALFD4, 289),
            ("SYS_EVENTFD2", SYS_EVENTFD2, 290),
            ("SYS_EPOLL_CREATE1", SYS_EPOLL_CREATE1, 291),
            ("SYS_DUP3", SYS_DUP3, 292),
            ("SYS_PIPE2", SYS_PIPE2, 293),
            ("SYS_PREADV", SYS_PREADV, 295),
            ("SYS_PWRITEV", SYS_PWRITEV, 296),
            ("SYS_RECVMMSG", SYS_RECVMMSG, 299),
            ("SYS_PRLIMIT64", SYS_PRLIMIT64, 302),
            ("SYS_SENDMMSG", SYS_SENDMMSG, 307),
            ("SYS_GETCPU", SYS_GETCPU, 309),
            ("SYS_RENAMEAT2", SYS_RENAMEAT2, 316),
            ("SYS_GETRANDOM", SYS_GETRANDOM, 318),
            ("SYS_MEMFD_CREATE", SYS_MEMFD_CREATE, 319),
            ("SYS_EXECVEAT", SYS_EXECVEAT, 322),
            ("SYS_MEMBARRIER", SYS_MEMBARRIER, 324),
            ("SYS_COPY_FILE_RANGE", SYS_COPY_FILE_RANGE, 326),
            ("SYS_STATX", SYS_STATX, 332),
            ("SYS_RSEQ", SYS_RSEQ, 334),
            ("SYS_CLONE3", SYS_CLONE3, 435),
            ("SYS_CLOSE_RANGE", SYS_CLOSE_RANGE, 436),
            ("SYS_OPENAT2", SYS_OPENAT2, 437),
            ("SYS_FACCESSAT2", SYS_FACCESSAT2, 439),
            ("SYS_EPOLL_PWAIT2", SYS_EPOLL_PWAIT2, 441),
        ];

        let mut seen: HashMap<u64, &str> = HashMap::with_capacity(table.len());
        for &(name, actual, expected) in table {
            assert_eq!(actual, expected, "x86-64 {name} mismatch");
            if let Some(prev) = seen.insert(actual, name) {
                panic!("duplicate x86-64 syscall number {actual}: {prev} and {name}");
            }
        }
    }
}
