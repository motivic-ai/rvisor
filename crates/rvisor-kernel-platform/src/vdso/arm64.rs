//! Arm64 (`aarch64`) Linux vDSO (`linux-vdso.so.1`) ELF64 image builder,
//! hardware counter readers, and installation helpers.
//!
//! ## Fixed Rule H2 Addresses (`ARM64_LAYOUT.vdso_reserved`)
//!
//! - `0x0000_7EFF_FFFF_0000`: `ARM64_LAYOUT.sigreturn_trampoline_page` (RX, untouched)
//! - `0x0000_7EFF_FFFF_1000`: unmapped guard page
//! - `0x0000_7EFF_FFFF_2000`: [`ARM64_VVAR_PAGE`] (RO to guest, RW to warden)
//! - `0x0000_7EFF_FFFF_3000`: [`ARM64_VDSO_PAGE`] (`AT_SYSINFO_EHDR`, RX to guest)
//!
//! All vDSO functions are position-independent AArch64 leaf routines using zero stack
//! memory and reaching `vvar` via `adrp x9, -4096` (`vvar == vdso - 4096`).

use rvisor_kernel_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_AARCH64, ET_DYN, EV_CURRENT, PF_R, PF_X, PT_DYNAMIC,
    PT_LOAD,
};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, MOV_X8_RT_SIGRETURN_INSN, SVC_0_INSN};
use rvisor_kernel_core::{
    BackingId, ExtentRun, GuestRange, Host, HostError, HostRegion, MapSource, Platform,
    PlatformError, Prot,
};

use super::{
    VDSO_CODE_PAGE_OFFSET, VDSO_PAGE_SIZE, VDSO_VVAR_PAGE_OFFSET, VVAR_OFF_CNTVCT_BASE,
    VVAR_OFF_MONO_BASE_NS, VVAR_OFF_MULT, VVAR_OFF_REAL_BASE_NS, VVAR_OFF_SEQ, VVAR_OFF_SHIFT,
    VvarError, VvarUpdater, elf_sysv_hash,
};

/// Fixed guest virtual address of the read-only arm64 `vvar` data page inside
/// [`ARM64_LAYOUT.vdso_reserved`](rvisor_kernel_arch::arm64::ARM64_LAYOUT) (Page 2).
pub const ARM64_VVAR_PAGE: u64 =
    ARM64_LAYOUT.sigreturn_trampoline_page + VDSO_VVAR_PAGE_OFFSET * ARM64_LAYOUT.page_size;

/// Fixed guest virtual address of the read+execute arm64 vDSO ELF64 image
/// (`AT_SYSINFO_EHDR`) inside [`ARM64_LAYOUT.vdso_reserved`](rvisor_kernel_arch::arm64::ARM64_LAYOUT) (Page 3).
pub const ARM64_VDSO_PAGE: u64 =
    ARM64_LAYOUT.sigreturn_trampoline_page + VDSO_CODE_PAGE_OFFSET * ARM64_LAYOUT.page_size;

/// Shared object name advertised in `DT_SONAME`.
pub const ARM64_VDSO_SONAME: &str = "linux-vdso.so.1";

/// GNU symbol version tag matching Linux arm64 vDSO (`LINUX_2.6.39`).
pub const ARM64_VDSO_VERSION: &str = "LINUX_2.6.39";

/// Exported vDSO symbol names.
pub const SYM_RT_SIGRETURN: &str = "__kernel_rt_sigreturn";
pub const SYM_CLOCK_GETTIME: &str = "__kernel_clock_gettime";
pub const SYM_CLOCK_GETRES: &str = "__kernel_clock_getres";
pub const SYM_GETTIMEOFDAY: &str = "__kernel_gettimeofday";

const _: () = {
    assert!(ARM64_VVAR_PAGE == 0x0000_7EFF_FFFF_2000);
    assert!(ARM64_VDSO_PAGE == 0x0000_7EFF_FFFF_3000);
    assert!(ARM64_VDSO_PAGE - ARM64_VVAR_PAGE == ARM64_LAYOUT.page_size);
    assert!(
        ARM64_LAYOUT
            .vdso_reserved
            .contains_range(ARM64_VVAR_PAGE, ARM64_LAYOUT.page_size)
    );
    assert!(
        ARM64_LAYOUT
            .vdso_reserved
            .contains_range(ARM64_VDSO_PAGE, ARM64_LAYOUT.page_size)
    );
    // Verify VvarData field offsets baked into the AArch64 vDSO machine code.
    assert!(VVAR_OFF_SEQ == 0x00);
    assert!(VVAR_OFF_CNTVCT_BASE == 0x08);
    assert!(VVAR_OFF_MONO_BASE_NS == 0x10);
    assert!(VVAR_OFF_REAL_BASE_NS == 0x18);
    assert!(VVAR_OFF_MULT == 0x20);
    assert!(VVAR_OFF_SHIFT == 0x24);
};

// ============================================================================
// Verified AArch64 vDSO `.text` machine code (476 bytes, 16-byte function alignment)
//
// Assembled and verified with GNU `as` + `objdump -d` on Linux 6.12 aarch64.
// All functions are stack-free leaf routines touching only caller-saved registers
// (`x0, x1, x8..x17`) and preserving `x0, x1` intact on syscall fallback paths.
// ============================================================================

/// Offset of `__kernel_rt_sigreturn` within `.text`.
const TEXT_OFF_RT_SIGRETURN: usize = 0x000;
const TEXT_SIZE_RT_SIGRETURN: usize = 8;

/// Offset of `__kernel_clock_gettime` within `.text`.
const TEXT_OFF_CLOCK_GETTIME: usize = 0x010;
const TEXT_SIZE_CLOCK_GETTIME: usize = 0x0C4;

/// Offset of `__kernel_clock_getres` within `.text`.
const TEXT_OFF_CLOCK_GETRES: usize = 0x0E0;
const TEXT_SIZE_CLOCK_GETRES: usize = 0x050;

/// Offset of `__kernel_gettimeofday` within `.text`.
const TEXT_OFF_GETTIMEOFDAY: usize = 0x130;
const TEXT_SIZE_GETTIMEOFDAY: usize = 0x0AC;

/// Verified AArch64 instruction stream for `.text` (119 instructions = 476 bytes).
const ARM64_VDSO_TEXT_INSNS: [u32; 119] = [
    // ---- 0x000: __kernel_rt_sigreturn (8 bytes + 8 bytes UDF #0 padding) ----
    MOV_X8_RT_SIGRETURN_INSN, // 0x000: mov  x8, #139 (SYS_rt_sigreturn)
    SVC_0_INSN,               // 0x004: svc  #0
    0x0000_0000,              // 0x008: udf  #0 (trap SIGILL if rt_sigreturn ever falls through)
    0x0000_0000,              // 0x00c: udf  #0
    // ---- 0x010: __kernel_clock_gettime(int clk_id [w0], struct timespec *tp [x1]) ----
    0xB400_0101, // 0x010: cbz  x1, +0x20 (.Lgt_fallback = 0x030)
    0x7100_041F, // 0x014: cmp  w0, #1 (CLOCK_MONOTONIC)
    0x5400_0120, // 0x018: b.eq +0x24 (.Lgt_mono = 0x03c)
    0x3400_0140, // 0x01c: cbz  w0, +0x28 (.Lgt_real = 0x044) (CLOCK_REALTIME)
    0x7100_181F, // 0x020: cmp  w0, #6 (CLOCK_MONOTONIC_COARSE)
    0x5400_00C0, // 0x024: b.eq +0x18 (.Lgt_mono = 0x03c)
    0x7100_141F, // 0x028: cmp  w0, #5 (CLOCK_REALTIME_COARSE)
    0x5400_00C0, // 0x02c: b.eq +0x18 (.Lgt_real = 0x044)
    // .Lgt_fallback (0x030):
    0xD280_0E28, // 0x030: mov  x8, #113 (SYS_clock_gettime)
    0xD400_0001, // 0x034: svc  #0
    0xD65F_03C0, // 0x038: ret
    // .Lgt_mono (0x03c):
    0xD280_020F, // 0x03c: mov  x15, #0x10 (offsetof(VvarData, mono_base_ns))
    0x1400_0002, // 0x040: b    +0x08 (.Lgt_read = 0x048)
    // .Lgt_real (0x044):
    0xD280_030F, // 0x044: mov  x15, #0x18 (offsetof(VvarData, real_base_ns))
    // .Lgt_read (0x048):
    0xF0FF_FFE9, // 0x048: adrp x9, -4096 (ARM64_VVAR_PAGE)
    // .Lgt_retry (0x04c):
    0x88DF_FD2A, // 0x04c: ldar w10, [x9]              (Acquire load seq)
    0x3700_03EA, // 0x050: tbnz w10, #0, +0x7c (.Lgt_yield = 0x0cc)
    0xD503_3FDF, // 0x054: isb                         (serialize cntvct_el0 after ldar)
    0xD53B_E04B, // 0x058: mrs  x11, cntvct_el0
    0xCA0B_0171, // 0x05c: eor  x17, x11, x11          (arch dependency on cntvct_el0)
    0x8B11_0131, // 0x060: add  x17, x9, x17           (x17 = vvar_base, dep on cntvct)
    0xF940_062C, // 0x064: ldr  x12, [x17, #0x08]      (cntvct_base)
    0xF86F_6A2D, // 0x068: ldr  x13, [x17, x15]        (mono_base_ns or real_base_ns)
    0xB940_222E, // 0x06c: ldr  w14, [x17, #0x20]      (mult)
    0xB940_2630, // 0x070: ldr  w16, [x17, #0x24]      (shift)
    0xD503_39BF, // 0x074: dmb  ishld                  (order loads & cntvct before seq2)
    0xB940_0131, // 0x078: ldr  w17, [x9]              (re-read seq)
    0x6B11_015F, // 0x07c: cmp  w10, w17
    0x54FF_FE61, // 0x080: b.ne -0x34 (.Lgt_retry = 0x04c)
    // Fall back to kernel if vvar is not yet calibrated (mult == 0 || shift == 0).
    0x34FF_FD6E, // 0x084: cbz  w14, -0x54 (.Lgt_fallback = 0x030)
    0x34FF_FD50, // 0x088: cbz  w16, -0x58 (.Lgt_fallback = 0x030)
    // delta = cntvct >= cntvct_base ? cntvct - cntvct_base : 0
    0xEB0C_016B, // 0x08c: subs x11, x11, x12
    0x9A8B_33EB, // 0x090: csel x11, xzr, x11, lo
    // 128-bit ((delta * mult) >> shift) with 1 <= shift <= 63
    0x9B0E_7D6C, // 0x094: mul   x12, x11, x14         (low 64 bits)
    0x9BCE_7D6B, // 0x098: umulh x11, x11, x14         (high 64 bits)
    0x9AD0_258C, // 0x09c: lsrv  x12, x12, x16         (lo >> shift)
    0xCB10_03F1, // 0x0a0: neg   x17, x16              (-shift mod 64 == 64 - shift)
    0x9AD1_216B, // 0x0a4: lslv  x11, x11, x17         (hi << (64 - shift))
    0xAA0B_018C, // 0x0a8: orr   x12, x12, x11         (elapsed_ns)
    0x8B0C_01AC, // 0x0ac: add   x12, x13, x12         (total_ns = base_ns + elapsed_ns)
    // Divide total_ns by 1_000_000_000 (0x3B9A_CA00)
    0xD299_400E, // 0x0b0: movz  x14, #0xca00
    0xF2A7_734E, // 0x0b4: movk  x14, #0x3b9a, lsl #16
    0x9ACE_098B, // 0x0b8: udiv  x11, x12, x14         (tv_sec)
    0x9B0E_B16C, // 0x0bc: msub  x12, x11, x14, x12    (tv_nsec)
    0xA900_302B, // 0x0c0: stp   x11, x12, [x1]
    0xD280_0000, // 0x0c4: mov   x0, #0
    0xD65F_03C0, // 0x0c8: ret
    // .Lgt_yield (0x0cc):
    0xD503_203F, // 0x0cc: yield
    0x17FF_FFDF, // 0x0d0: b    -0x84 (.Lgt_retry = 0x04c)
    0xD503_201F, // 0x0d4: nop
    0xD503_201F, // 0x0d8: nop
    0xD503_201F, // 0x0dc: nop
    // ---- 0x0e0: __kernel_clock_getres(int clk_id [w0], struct timespec *res [x1]) ----
    0x7100_041F, // 0x0e0: cmp  w0, #1 (CLOCK_MONOTONIC)
    0x5400_0120, // 0x0e4: b.eq +0x24 (.Lgr_hr = 0x108)
    0x3400_0100, // 0x0e8: cbz  w0, +0x20 (.Lgr_hr = 0x108) (CLOCK_REALTIME)
    0x7100_181F, // 0x0ec: cmp  w0, #6 (CLOCK_MONOTONIC_COARSE)
    0x5400_0140, // 0x0f0: b.eq +0x28 (.Lgr_coarse = 0x118)
    0x7100_141F, // 0x0f4: cmp  w0, #5 (CLOCK_REALTIME_COARSE)
    0x5400_0100, // 0x0f8: b.eq +0x20 (.Lgr_coarse = 0x118)
    0xD280_0E48, // 0x0fc: mov  x8, #114 (SYS_clock_getres)
    0xD400_0001, // 0x100: svc  #0
    0xD65F_03C0, // 0x104: ret
    // .Lgr_hr (0x108):
    0xB400_0101, // 0x108: cbz  x1, +0x20 (.Lgr_ok = 0x128)
    0xD280_0029, // 0x10c: mov  x9, #1
    0xA900_243F, // 0x110: stp  xzr, x9, [x1]
    0x1400_0005, // 0x114: b    +0x14 (.Lgr_ok = 0x128)
    // .Lgr_coarse (0x118):
    0xB400_0081, // 0x118: cbz  x1, +0x10 (.Lgr_ok = 0x128)
    0xD288_4809, // 0x11c: movz x9, #0x4240            (1_000_000 = 0x000F_4240)
    0xF2A0_01E9, // 0x120: movk x9, #0x000f, lsl #16
    0xA900_243F, // 0x124: stp  xzr, x9, [x1]
    // .Lgr_ok (0x128):
    0xD280_0000, // 0x128: mov  x0, #0
    0xD65F_03C0, // 0x12c: ret
    // ---- 0x130: __kernel_gettimeofday(struct timeval *tv [x0], struct timezone *tz [x1]) ----
    0xB400_0440, // 0x130: cbz  x0, +0x88 (.Lgtod_tz_only = 0x1b8)
    0xF0FF_FFE9, // 0x134: adrp x9, -4096 (ARM64_VVAR_PAGE)
    // .Lgtod_retry (0x138):
    0x88DF_FD2A, // 0x138: ldar w10, [x9]
    0x3700_046A, // 0x13c: tbnz w10, #0, +0x8c (.Lgtod_yield = 0x1c8)
    0xD503_3FDF, // 0x140: isb
    0xD53B_E04B, // 0x144: mrs  x11, cntvct_el0
    0xCA0B_0171, // 0x148: eor  x17, x11, x11
    0x8B11_0131, // 0x14c: add  x17, x9, x17
    0xF940_062C, // 0x150: ldr  x12, [x17, #0x08]      (cntvct_base)
    0xF940_0E2D, // 0x154: ldr  x13, [x17, #0x18]      (real_base_ns)
    0xB940_222E, // 0x158: ldr  w14, [x17, #0x20]      (mult)
    0xB940_2630, // 0x15c: ldr  w16, [x17, #0x24]      (shift)
    0xD503_39BF, // 0x160: dmb  ishld
    0xB940_0131, // 0x164: ldr  w17, [x9]
    0x6B11_015F, // 0x168: cmp  w10, w17
    0x54FF_FE61, // 0x16c: b.ne -0x34 (.Lgtod_retry = 0x138)
    0x3400_030E, // 0x170: cbz  w14, +0x60 (.Lgtod_fallback = 0x1d0)
    0x3400_02F0, // 0x174: cbz  w16, +0x5c (.Lgtod_fallback = 0x1d0)
    0xEB0C_016B, // 0x178: subs x11, x11, x12
    0x9A8B_33EB, // 0x17c: csel x11, xzr, x11, lo
    0x9B0E_7D6C, // 0x180: mul   x12, x11, x14
    0x9BCE_7D6B, // 0x184: umulh x11, x11, x14
    0x9AD0_258C, // 0x188: lsrv  x12, x12, x16
    0xCB10_03F1, // 0x18c: neg   x17, x16
    0x9AD1_216B, // 0x190: lslv  x11, x11, x17
    0xAA0B_018C, // 0x194: orr   x12, x12, x11
    0x8B0C_01AC, // 0x198: add   x12, x13, x12
    0xD299_400E, // 0x19c: movz  x14, #0xca00
    0xF2A7_734E, // 0x1a0: movk  x14, #0x3b9a, lsl #16
    0x9ACE_098B, // 0x1a4: udiv  x11, x12, x14         (tv_sec)
    0x9B0E_B16C, // 0x1a8: msub  x12, x11, x14, x12    (tv_nsec)
    0xD280_7D0E, // 0x1ac: mov   x14, #1000
    0x9ACE_098C, // 0x1b0: udiv  x12, x12, x14         (tv_usec = tv_nsec / 1000)
    0xA900_300B, // 0x1b4: stp   x11, x12, [x0]
    // .Lgtod_tz_only (0x1b8):
    0xB400_0041, // 0x1b8: cbz  x1, +0x08 (.Lgtod_ok = 0x1c0)
    0x2900_7C3F, // 0x1bc: stp  wzr, wzr, [x1]
    // .Lgtod_ok (0x1c0):
    0xD280_0000, // 0x1c0: mov  x0, #0
    0xD65F_03C0, // 0x1c4: ret
    // .Lgtod_yield (0x1c8):
    0xD503_203F, // 0x1c8: yield
    0x17FF_FFDB, // 0x1cc: b    -0x94 (.Lgtod_retry = 0x138)
    // .Lgtod_fallback (0x1d0):
    0xD280_1528, // 0x1d0: mov  x8, #169 (SYS_gettimeofday)
    0xD400_0001, // 0x1d4: svc  #0
    0xD65F_03C0, // 0x1d8: ret
];

const TEXT_LEN: usize = ARM64_VDSO_TEXT_INSNS.len() * 4;

// ============================================================================
// ELF64 ET_DYN Image Layout (fits inside 1 × 4 KiB page)
// ============================================================================

const EHDR_OFF: usize = 0x000;
const EHDR_SIZE: usize = 64;

const PHDR_OFF: usize = 0x040;
const PHDR_SIZE: usize = 56;
const PHDR_COUNT: usize = 2; // PT_LOAD, PT_DYNAMIC

const HASH_OFF: usize = 0x0B0;
const HASH_NBUCKET: usize = 7;
const DYNSYM_COUNT: usize = 6; // UND, LINUX_2.6.39, 4 __kernel_* functions
const HASH_SIZE: usize = (2 + HASH_NBUCKET + DYNSYM_COUNT) * 4; // 60 bytes (0x0B0..0x0EC)

const DYNSYM_OFF: usize = 0x0F0; // 8-byte aligned
const DYNSYM_ENTSIZE: usize = 24;
const DYNSYM_SIZE: usize = DYNSYM_COUNT * DYNSYM_ENTSIZE; // 144 bytes (0x0F0..0x180)

const DYNSTR_BYTES: &[u8] = b"\0linux-vdso.so.1\0LINUX_2.6.39\0__kernel_rt_sigreturn\0__kernel_clock_gettime\0__kernel_clock_getres\0__kernel_gettimeofday\0";
const DYNSTR_OFF: usize = 0x180;
const DYNSTR_SIZE: usize = DYNSTR_BYTES.len(); // 119 bytes (0x180..0x1F7)

const STR_OFF_SONAME: u32 = 1;
const STR_OFF_VER: u32 = 17;
const STR_OFF_RT_SIGRETURN: u32 = 30;
const STR_OFF_CLOCK_GETTIME: u32 = 52;
const STR_OFF_CLOCK_GETRES: u32 = 75;
const STR_OFF_GETTIMEOFDAY: u32 = 97;

const VERSYM_OFF: usize = 0x200; // 2-byte aligned
const VERSYM_SIZE: usize = DYNSYM_COUNT * 2; // 12 bytes (0x200..0x20C)

const VERDEF_OFF: usize = 0x210; // 8-byte aligned
const VERDEF_SIZE: usize = 56; // 2 * (20-byte Verdef + 8-byte Verdaux) (0x210..0x248)

const DYNAMIC_OFF: usize = 0x248; // 8-byte aligned
const DYNAMIC_COUNT: usize = 11;
const DYNAMIC_SIZE: usize = DYNAMIC_COUNT * 16; // 176 bytes (0x248..0x2F8)

const TEXT_OFF: usize = 0x300; // 16-byte aligned (0x300..0x4DC)

const SHSTRTAB_BYTES: &[u8] =
    b"\0.hash\0.dynsym\0.dynstr\0.gnu.version\0.gnu.version_d\0.dynamic\0.text\0.shstrtab\0";
const SHSTRTAB_OFF: usize = 0x500;
const SHSTRTAB_SIZE: usize = SHSTRTAB_BYTES.len(); // 76 bytes (0x500..0x54C)

const SHNAME_HASH: u32 = 1;
const SHNAME_DYNSYM: u32 = 7;
const SHNAME_DYNSTR: u32 = 15;
const SHNAME_VERSYM: u32 = 23;
const SHNAME_VERDEF: u32 = 36;
const SHNAME_DYNAMIC: u32 = 51;
const SHNAME_TEXT: u32 = 60;
const SHNAME_SHSTRTAB: u32 = 66;

const SHDR_OFF: usize = 0x580; // 8-byte aligned
const SHDR_SIZE: usize = 64;
const SHDR_COUNT: usize = 9;

// ELF constants for section/dynamic/symbol/version tables.
const DT_NULL: u64 = 0;
const DT_HASH: u64 = 4;
const DT_STRTAB: u64 = 5;
const DT_SYMTAB: u64 = 6;
const DT_STRSZ: u64 = 10;
const DT_SYMENT: u64 = 11;
const DT_SONAME: u64 = 14;
const DT_FLAGS: u64 = 30;
const DT_VERSYM: u64 = 0x6FFF_FFF0;
const DT_VERDEF: u64 = 0x6FFF_FFFC;
const DT_VERDEFNUM: u64 = 0x6FFF_FFFD;
const DF_SYMBOLIC: u64 = 0x2;

const SHT_PROGBITS: u32 = 1;
const SHT_STRTAB: u32 = 3;
const SHT_HASH: u32 = 5;
const SHT_DYNAMIC: u32 = 6;
const SHT_DYNSYM: u32 = 11;
const SHT_GNU_VERDEF: u32 = 0x6FFF_FFFD;
const SHT_GNU_VERSYM: u32 = 0x6FFF_FFFF;

const SHF_ALLOC: u64 = 0x2;
const SHF_EXECINSTR: u64 = 0x4;

const SHN_ABS: u16 = 0xFFF1;
const SHNDX_TEXT: u16 = 7;

const STB_GLOBAL: u8 = 1;
const STT_OBJECT: u8 = 1;
const STT_FUNC: u8 = 2;
const VER_FLG_BASE: u16 = 1;

const _: () = {
    assert!(EHDR_OFF + EHDR_SIZE == PHDR_OFF);
    assert!(PHDR_OFF + PHDR_COUNT * PHDR_SIZE <= HASH_OFF);
    assert!(HASH_OFF + HASH_SIZE <= DYNSYM_OFF);
    assert!(DYNSYM_OFF + DYNSYM_SIZE <= DYNSTR_OFF);
    assert!(DYNSTR_OFF + DYNSTR_SIZE <= VERSYM_OFF);
    assert!(VERSYM_OFF + VERSYM_SIZE <= VERDEF_OFF);
    assert!(VERDEF_OFF + VERDEF_SIZE <= DYNAMIC_OFF);
    assert!(DYNAMIC_OFF + DYNAMIC_SIZE <= TEXT_OFF);
    assert!(TEXT_OFF + TEXT_LEN <= SHSTRTAB_OFF);
    assert!(SHSTRTAB_OFF + SHSTRTAB_SIZE <= SHDR_OFF);
    assert!(SHDR_OFF + SHDR_COUNT * SHDR_SIZE <= VDSO_PAGE_SIZE);

    assert!(TEXT_OFF_RT_SIGRETURN + TEXT_SIZE_RT_SIGRETURN <= TEXT_OFF_CLOCK_GETTIME);
    assert!(TEXT_OFF_CLOCK_GETTIME + TEXT_SIZE_CLOCK_GETTIME <= TEXT_OFF_CLOCK_GETRES);
    assert!(TEXT_OFF_CLOCK_GETRES + TEXT_SIZE_CLOCK_GETRES <= TEXT_OFF_GETTIMEOFDAY);
    assert!(TEXT_OFF_GETTIMEOFDAY + TEXT_SIZE_GETTIMEOFDAY == TEXT_LEN);

    // Verify exact string table offsets match NUL boundaries.
    assert!(DYNSTR_BYTES[STR_OFF_SONAME as usize - 1] == 0);
    assert!(DYNSTR_BYTES[STR_OFF_VER as usize - 1] == 0);
    assert!(DYNSTR_BYTES[STR_OFF_RT_SIGRETURN as usize - 1] == 0);
    assert!(DYNSTR_BYTES[STR_OFF_CLOCK_GETTIME as usize - 1] == 0);
    assert!(DYNSTR_BYTES[STR_OFF_CLOCK_GETRES as usize - 1] == 0);
    assert!(DYNSTR_BYTES[STR_OFF_GETTIMEOFDAY as usize - 1] == 0);

    assert!(SHSTRTAB_BYTES[SHNAME_HASH as usize - 1] == 0);
    assert!(SHSTRTAB_BYTES[SHNAME_DYNSYM as usize - 1] == 0);
    assert!(SHSTRTAB_BYTES[SHNAME_DYNSTR as usize - 1] == 0);
    assert!(SHSTRTAB_BYTES[SHNAME_VERSYM as usize - 1] == 0);
    assert!(SHSTRTAB_BYTES[SHNAME_VERDEF as usize - 1] == 0);
    assert!(SHSTRTAB_BYTES[SHNAME_DYNAMIC as usize - 1] == 0);
    assert!(SHSTRTAB_BYTES[SHNAME_TEXT as usize - 1] == 0);
    assert!(SHSTRTAB_BYTES[SHNAME_SHSTRTAB as usize - 1] == 0);
};

#[inline]
const fn put_u16(buf: &mut [u8], off: usize, v: u16) {
    let b = v.to_le_bytes();
    buf[off] = b[0];
    buf[off + 1] = b[1];
}

#[inline]
const fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    let b = v.to_le_bytes();
    buf[off] = b[0];
    buf[off + 1] = b[1];
    buf[off + 2] = b[2];
    buf[off + 3] = b[3];
}

#[inline]
const fn put_u64(buf: &mut [u8], off: usize, v: u64) {
    let b = v.to_le_bytes();
    buf[off] = b[0];
    buf[off + 1] = b[1];
    buf[off + 2] = b[2];
    buf[off + 3] = b[3];
    buf[off + 4] = b[4];
    buf[off + 5] = b[5];
    buf[off + 6] = b[6];
    buf[off + 7] = b[7];
}

#[inline]
const fn copy_bytes(buf: &mut [u8], off: usize, src: &[u8]) {
    let mut i = 0;
    while i < src.len() {
        buf[off + i] = src[i];
        i += 1;
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
const fn put_phdr(
    buf: &mut [u8],
    index: usize,
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    p_align: u64,
) {
    let off = PHDR_OFF + index * PHDR_SIZE;
    put_u32(buf, off, p_type);
    put_u32(buf, off + 4, p_flags);
    put_u64(buf, off + 8, p_offset);
    put_u64(buf, off + 16, p_vaddr);
    put_u64(buf, off + 24, p_vaddr); // p_paddr == p_vaddr
    put_u64(buf, off + 32, p_filesz);
    put_u64(buf, off + 40, p_memsz);
    put_u64(buf, off + 48, p_align);
}

#[inline]
const fn put_sym(
    buf: &mut [u8],
    index: usize,
    st_name: u32,
    st_info: u8,
    st_shndx: u16,
    st_value: u64,
    st_size: u64,
) {
    let off = DYNSYM_OFF + index * DYNSYM_ENTSIZE;
    put_u32(buf, off, st_name);
    buf[off + 4] = st_info;
    buf[off + 5] = 0; // STV_DEFAULT
    put_u16(buf, off + 6, st_shndx);
    put_u64(buf, off + 8, st_value);
    put_u64(buf, off + 16, st_size);
}

#[inline]
const fn put_dyn(buf: &mut [u8], index: usize, tag: u64, val: u64) {
    let off = DYNAMIC_OFF + index * 16;
    put_u64(buf, off, tag);
    put_u64(buf, off + 8, val);
}

#[allow(clippy::too_many_arguments)]
#[inline]
const fn put_shdr(
    buf: &mut [u8],
    index: usize,
    sh_name: u32,
    sh_type: u32,
    sh_flags: u64,
    sh_addr: u64,
    sh_offset: u64,
    sh_size: u64,
    sh_link: u32,
    sh_info: u32,
    sh_addralign: u64,
    sh_entsize: u64,
) {
    let off = SHDR_OFF + index * SHDR_SIZE;
    put_u32(buf, off, sh_name);
    put_u32(buf, off + 4, sh_type);
    put_u64(buf, off + 8, sh_flags);
    put_u64(buf, off + 16, sh_addr);
    put_u64(buf, off + 24, sh_offset);
    put_u64(buf, off + 32, sh_size);
    put_u32(buf, off + 40, sh_link);
    put_u32(buf, off + 44, sh_info);
    put_u64(buf, off + 48, sh_addralign);
    put_u64(buf, off + 56, sh_entsize);
}

/// Build the complete 4 KiB arm64 Linux vDSO (`linux-vdso.so.1`) ELF64 `ET_DYN` image.
///
/// Exports:
/// - `__kernel_rt_sigreturn@@LINUX_2.6.39`
/// - `__kernel_clock_gettime@@LINUX_2.6.39`
/// - `__kernel_clock_getres@@LINUX_2.6.39`
/// - `__kernel_gettimeofday@@LINUX_2.6.39`
///
/// Zero external dependencies and deterministic across all host platforms.
pub const fn build_arm64_vdso_image() -> [u8; VDSO_PAGE_SIZE] {
    let mut img = [0u8; VDSO_PAGE_SIZE];

    // 1. Elf64_Ehdr (0x000..0x040)
    copy_bytes(&mut img, 0, &ELF_MAGIC);
    img[4] = ELFCLASS64;
    img[5] = ELFDATA2LSB;
    img[6] = EV_CURRENT;
    img[7] = 0; // ELFOSABI_NONE (System V)
    put_u16(&mut img, 16, ET_DYN);
    put_u16(&mut img, 18, EM_AARCH64);
    put_u32(&mut img, 20, EV_CURRENT as u32);
    put_u64(&mut img, 24, 0); // e_entry
    put_u64(&mut img, 32, PHDR_OFF as u64);
    put_u64(&mut img, 40, SHDR_OFF as u64);
    put_u32(&mut img, 48, 0); // e_flags
    put_u16(&mut img, 52, EHDR_SIZE as u16);
    put_u16(&mut img, 54, PHDR_SIZE as u16);
    put_u16(&mut img, 56, PHDR_COUNT as u16);
    put_u16(&mut img, 58, SHDR_SIZE as u16);
    put_u16(&mut img, 60, SHDR_COUNT as u16);
    put_u16(&mut img, 62, 8); // e_shstrndx = .shstrtab

    // 2. Program headers (0x040..0x0B0)
    put_phdr(
        &mut img,
        0,
        PT_LOAD,
        PF_R | PF_X,
        0,
        0,
        VDSO_PAGE_SIZE as u64,
        VDSO_PAGE_SIZE as u64,
        VDSO_PAGE_SIZE as u64,
    );
    put_phdr(
        &mut img,
        1,
        PT_DYNAMIC,
        PF_R,
        DYNAMIC_OFF as u64,
        DYNAMIC_OFF as u64,
        DYNAMIC_SIZE as u64,
        DYNAMIC_SIZE as u64,
        8,
    );

    // 3. SysV ELF `.hash` table (0x0B0..0x0EC)
    let mut buckets = [0u32; HASH_NBUCKET];
    let mut chains = [0u32; DYNSYM_COUNT];
    let sym_names: [&[u8]; DYNSYM_COUNT] = [
        b"",
        ARM64_VDSO_VERSION.as_bytes(),
        SYM_RT_SIGRETURN.as_bytes(),
        SYM_CLOCK_GETTIME.as_bytes(),
        SYM_CLOCK_GETRES.as_bytes(),
        SYM_GETTIMEOFDAY.as_bytes(),
    ];
    let mut sym_idx = 1usize;
    while sym_idx < DYNSYM_COUNT {
        let b = (elf_sysv_hash(sym_names[sym_idx]) as usize) % HASH_NBUCKET;
        chains[sym_idx] = buckets[b];
        buckets[b] = sym_idx as u32;
        sym_idx += 1;
    }
    put_u32(&mut img, HASH_OFF, HASH_NBUCKET as u32);
    put_u32(&mut img, HASH_OFF + 4, DYNSYM_COUNT as u32);
    let mut bi = 0usize;
    while bi < HASH_NBUCKET {
        put_u32(&mut img, HASH_OFF + 8 + bi * 4, buckets[bi]);
        bi += 1;
    }
    let mut ci = 0usize;
    while ci < DYNSYM_COUNT {
        put_u32(
            &mut img,
            HASH_OFF + 8 + HASH_NBUCKET * 4 + ci * 4,
            chains[ci],
        );
        ci += 1;
    }

    // 4. `.dynsym` (0x0F0..0x180)
    // Entry 0: STN_UNDEF (already zeroed)
    put_sym(
        &mut img,
        1,
        STR_OFF_VER,
        (STB_GLOBAL << 4) | STT_OBJECT,
        SHN_ABS,
        0,
        0,
    );
    put_sym(
        &mut img,
        2,
        STR_OFF_RT_SIGRETURN,
        (STB_GLOBAL << 4) | STT_FUNC,
        SHNDX_TEXT,
        (TEXT_OFF + TEXT_OFF_RT_SIGRETURN) as u64,
        TEXT_SIZE_RT_SIGRETURN as u64,
    );
    put_sym(
        &mut img,
        3,
        STR_OFF_CLOCK_GETTIME,
        (STB_GLOBAL << 4) | STT_FUNC,
        SHNDX_TEXT,
        (TEXT_OFF + TEXT_OFF_CLOCK_GETTIME) as u64,
        TEXT_SIZE_CLOCK_GETTIME as u64,
    );
    put_sym(
        &mut img,
        4,
        STR_OFF_CLOCK_GETRES,
        (STB_GLOBAL << 4) | STT_FUNC,
        SHNDX_TEXT,
        (TEXT_OFF + TEXT_OFF_CLOCK_GETRES) as u64,
        TEXT_SIZE_CLOCK_GETRES as u64,
    );
    put_sym(
        &mut img,
        5,
        STR_OFF_GETTIMEOFDAY,
        (STB_GLOBAL << 4) | STT_FUNC,
        SHNDX_TEXT,
        (TEXT_OFF + TEXT_OFF_GETTIMEOFDAY) as u64,
        TEXT_SIZE_GETTIMEOFDAY as u64,
    );

    // 5. `.dynstr` (0x180..0x1F7)
    copy_bytes(&mut img, DYNSTR_OFF, DYNSTR_BYTES);

    // 6. `.gnu.version` (0x200..0x20C): index 0 = local (0), indices 1..5 = LINUX_2.6.39 (2)
    put_u16(&mut img, VERSYM_OFF, 0);
    let mut vi = 1usize;
    while vi < DYNSYM_COUNT {
        put_u16(&mut img, VERSYM_OFF + vi * 2, 2);
        vi += 1;
    }

    // 7. `.gnu.version_d` (0x210..0x248): base "linux-vdso.so.1" (ndx 1) + "LINUX_2.6.39" (ndx 2)
    // Entry 0 (offset 0x210, 28 bytes):
    put_u16(&mut img, VERDEF_OFF, 1); // vd_version
    put_u16(&mut img, VERDEF_OFF + 2, VER_FLG_BASE); // vd_flags
    put_u16(&mut img, VERDEF_OFF + 4, 1); // vd_ndx
    put_u16(&mut img, VERDEF_OFF + 6, 1); // vd_cnt
    put_u32(
        &mut img,
        VERDEF_OFF + 8,
        elf_sysv_hash(ARM64_VDSO_SONAME.as_bytes()),
    ); // vd_hash
    put_u32(&mut img, VERDEF_OFF + 12, 20); // vd_aux
    put_u32(&mut img, VERDEF_OFF + 16, 28); // vd_next
    put_u32(&mut img, VERDEF_OFF + 20, STR_OFF_SONAME); // vda_name
    put_u32(&mut img, VERDEF_OFF + 24, 0); // vda_next

    // Entry 1 (offset 0x22C, 28 bytes):
    let vd1 = VERDEF_OFF + 28;
    put_u16(&mut img, vd1, 1); // vd_version
    put_u16(&mut img, vd1 + 2, 0); // vd_flags
    put_u16(&mut img, vd1 + 4, 2); // vd_ndx
    put_u16(&mut img, vd1 + 6, 1); // vd_cnt
    put_u32(
        &mut img,
        vd1 + 8,
        elf_sysv_hash(ARM64_VDSO_VERSION.as_bytes()),
    ); // vd_hash
    put_u32(&mut img, vd1 + 12, 20); // vd_aux
    put_u32(&mut img, vd1 + 16, 0); // vd_next
    put_u32(&mut img, vd1 + 20, STR_OFF_VER); // vda_name
    put_u32(&mut img, vd1 + 24, 0); // vda_next

    // 8. `.dynamic` (0x248..0x2F8)
    put_dyn(&mut img, 0, DT_SONAME, STR_OFF_SONAME as u64);
    put_dyn(&mut img, 1, DT_HASH, HASH_OFF as u64);
    put_dyn(&mut img, 2, DT_STRTAB, DYNSTR_OFF as u64);
    put_dyn(&mut img, 3, DT_SYMTAB, DYNSYM_OFF as u64);
    put_dyn(&mut img, 4, DT_STRSZ, DYNSTR_SIZE as u64);
    put_dyn(&mut img, 5, DT_SYMENT, DYNSYM_ENTSIZE as u64);
    put_dyn(&mut img, 6, DT_VERSYM, VERSYM_OFF as u64);
    put_dyn(&mut img, 7, DT_VERDEF, VERDEF_OFF as u64);
    put_dyn(&mut img, 8, DT_VERDEFNUM, 2);
    put_dyn(&mut img, 9, DT_FLAGS, DF_SYMBOLIC);
    put_dyn(&mut img, 10, DT_NULL, 0);

    // 9. `.text` (0x300..0x4DC)
    let mut ti = 0usize;
    while ti < ARM64_VDSO_TEXT_INSNS.len() {
        put_u32(&mut img, TEXT_OFF + ti * 4, ARM64_VDSO_TEXT_INSNS[ti]);
        ti += 1;
    }

    // 10. `.shstrtab` (0x500..0x54B)
    copy_bytes(&mut img, SHSTRTAB_OFF, SHSTRTAB_BYTES);

    // 11. Section headers (0x580..0x7C0)
    // [0] NULL (already zeroed)
    put_shdr(
        &mut img,
        1,
        SHNAME_HASH,
        SHT_HASH,
        SHF_ALLOC,
        HASH_OFF as u64,
        HASH_OFF as u64,
        HASH_SIZE as u64,
        2, // .dynsym
        0,
        4,
        4,
    );
    put_shdr(
        &mut img,
        2,
        SHNAME_DYNSYM,
        SHT_DYNSYM,
        SHF_ALLOC,
        DYNSYM_OFF as u64,
        DYNSYM_OFF as u64,
        DYNSYM_SIZE as u64,
        3, // .dynstr
        1, // first global symbol index
        8,
        DYNSYM_ENTSIZE as u64,
    );
    put_shdr(
        &mut img,
        3,
        SHNAME_DYNSTR,
        SHT_STRTAB,
        SHF_ALLOC,
        DYNSTR_OFF as u64,
        DYNSTR_OFF as u64,
        DYNSTR_SIZE as u64,
        0,
        0,
        1,
        0,
    );
    put_shdr(
        &mut img,
        4,
        SHNAME_VERSYM,
        SHT_GNU_VERSYM,
        SHF_ALLOC,
        VERSYM_OFF as u64,
        VERSYM_OFF as u64,
        VERSYM_SIZE as u64,
        2, // .dynsym
        0,
        2,
        2,
    );
    put_shdr(
        &mut img,
        5,
        SHNAME_VERDEF,
        SHT_GNU_VERDEF,
        SHF_ALLOC,
        VERDEF_OFF as u64,
        VERDEF_OFF as u64,
        VERDEF_SIZE as u64,
        3, // .dynstr
        2, // number of version definitions
        8,
        0,
    );
    put_shdr(
        &mut img,
        6,
        SHNAME_DYNAMIC,
        SHT_DYNAMIC,
        SHF_ALLOC,
        DYNAMIC_OFF as u64,
        DYNAMIC_OFF as u64,
        DYNAMIC_SIZE as u64,
        3, // .dynstr
        0,
        8,
        16,
    );
    put_shdr(
        &mut img,
        7,
        SHNAME_TEXT,
        SHT_PROGBITS,
        SHF_ALLOC | SHF_EXECINSTR,
        TEXT_OFF as u64,
        TEXT_OFF as u64,
        TEXT_LEN as u64,
        0,
        0,
        16,
        0,
    );
    put_shdr(
        &mut img,
        8,
        SHNAME_SHSTRTAB,
        SHT_STRTAB,
        0,
        0,
        SHSTRTAB_OFF as u64,
        SHSTRTAB_SIZE as u64,
        0,
        0,
        1,
        0,
    );

    img
}

// ============================================================================
// Linux arm64 hardware counter readers
// ============================================================================

/// Read the AArch64 virtual counter (`CNTVCT_EL0`) with a preceding `isb` so the
/// counter read cannot be speculatively hoisted across surrounding barriers.
///
/// Intentionally omits `nomem` so the compiler treats this `asm!` block as a memory
/// ordering barrier and never hoists/sinks surrounding host clock reads or seqlock
/// accesses across the counter sample (matching Linux `arch_counter_get_cntvct`).
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[inline]
pub fn read_cntvct_el0() -> u64 {
    let val: u64;
    // SAFETY: `CNTVCT_EL0` is readable from EL0 on Linux arm64; `isb` serializes execution.
    unsafe {
        core::arch::asm!(
            "isb",
            "mrs {val}, cntvct_el0",
            val = out(reg) val,
            options(nostack, preserves_flags),
        );
    }
    val
}

/// Read the AArch64 counter-timer frequency register (`CNTFRQ_EL0`) in Hz.
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[inline]
pub fn read_cntfrq_el0() -> u64 {
    let val: u64;
    // SAFETY: `CNTFRQ_EL0` is a constant read-only frequency register readable from EL0.
    unsafe {
        core::arch::asm!(
            "mrs {val}, cntfrq_el0",
            val = out(reg) val,
            options(nomem, nostack, preserves_flags),
        );
    }
    val
}

// ============================================================================
// Platform Installation Helper
// ============================================================================

/// Error returned when installing the arm64 vDSO and `vvar` pages into a guest address space.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum VdsoInstallError {
    Host(HostError),
    Platform(PlatformError),
    Vvar(VvarError),
}

impl From<HostError> for VdsoInstallError {
    fn from(e: HostError) -> Self {
        Self::Host(e)
    }
}

impl From<PlatformError> for VdsoInstallError {
    fn from(e: PlatformError) -> Self {
        Self::Platform(e)
    }
}

impl From<VvarError> for VdsoInstallError {
    fn from(e: VvarError) -> Self {
        Self::Vvar(e)
    }
}

impl core::fmt::Display for VdsoInstallError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Host(e) => write!(f, "vdso host error: {e:?}"),
            Self::Platform(e) => write!(f, "vdso platform error: {e:?}"),
            Self::Vvar(e) => write!(f, "vdso vvar error: {e}"),
        }
    }
}

impl std::error::Error for VdsoInstallError {}

/// Installed arm64 vDSO + `vvar` mapping handles and warden-side [`VvarUpdater`].
///
/// Fields are encapsulated so external code cannot silently alias or prematurely
/// release the `vvar` region while `updater` holds a pointer to it. Use
/// [`Self::uninstall`] to unmap from a live address space and release both backing
/// regions, or [`Self::release`] after the guest address space has already been dropped.
pub struct InstalledArm64Vdso {
    vvar_region: HostRegion,
    vdso_region: HostRegion,
    updater: VvarUpdater,
}

impl InstalledArm64Vdso {
    /// Backing [`HostRegion`] of the `vvar` data page.
    ///
    /// Callers must NOT pass `vvar_region().id` to `Host::release_region` while this
    /// [`InstalledArm64Vdso`] is alive; use [`Self::uninstall`] or [`Self::release`].
    #[inline]
    pub const fn vvar_region(&self) -> HostRegion {
        self.vvar_region
    }

    /// Backing [`HostRegion`] of the ELF64 vDSO code page.
    #[inline]
    pub const fn vdso_region(&self) -> HostRegion {
        self.vdso_region
    }

    /// Guest virtual address of the read-only `vvar` page ([`ARM64_VVAR_PAGE`]).
    #[inline]
    pub const fn vvar_guest_addr(&self) -> u64 {
        ARM64_VVAR_PAGE
    }

    /// Guest virtual address of the read+exec vDSO ELF64 image (`AT_SYSINFO_EHDR`,
    /// [`ARM64_VDSO_PAGE`]).
    #[inline]
    pub const fn vdso_guest_addr(&self) -> u64 {
        ARM64_VDSO_PAGE
    }

    /// Borrow the warden-side [`VvarUpdater`] (for snapshots / inspection).
    #[inline]
    pub fn updater(&self) -> &VvarUpdater {
        &self.updater
    }

    /// Mutably borrow the warden-side [`VvarUpdater`] (for calibration, clone generation
    /// bumps, snapshot freezing, or syscall-fallback toggling).
    #[inline]
    pub fn updater_mut(&mut self) -> &mut VvarUpdater {
        &mut self.updater
    }

    /// Unmap both `vdso` and `vvar` pages from a still-live `space`, consume `updater`,
    /// and release both backing [`HostRegion`]s back to `host`.
    pub fn uninstall<H: Host, P: Platform>(
        self,
        host: &H,
        platform: &P,
        space: &P::AddressSpace,
    ) -> Result<(), VdsoInstallError> {
        let Self {
            vvar_region,
            vdso_region,
            updater: _,
        } = self;
        let u1 = platform.unmap(
            space,
            GuestRange::new(ARM64_VDSO_PAGE, VDSO_PAGE_SIZE as u64),
        );
        let u2 = platform.unmap(
            space,
            GuestRange::new(ARM64_VVAR_PAGE, VDSO_PAGE_SIZE as u64),
        );
        let r1 = host.release_region(vvar_region.id);
        let r2 = host.release_region(vdso_region.id);
        u1?;
        u2?;
        r1?;
        r2?;
        Ok(())
    }

    /// Release both backing [`HostRegion`]s back to `host` after consuming the updater.
    ///
    /// Use this when the guest address space has already been dropped; for a live
    /// address space, prefer [`Self::uninstall`].
    pub fn release(self, host: &dyn Host) -> Result<(), HostError> {
        let Self {
            vvar_region,
            vdso_region,
            updater: _,
        } = self;
        let r1 = host.release_region(vvar_region.id);
        let r2 = host.release_region(vdso_region.id);
        r1.and(r2)
    }
}

/// Allocate and map the arm64 `vvar` (RO at [`ARM64_VVAR_PAGE`]) and `vdso` (RX at
/// [`ARM64_VDSO_PAGE`]) pages into `space` using `host` and `platform`.
///
/// On Linux arm64, also performs an initial [`VvarUpdater::calibrate_from_host`] so
/// the guest can immediately execute zero-trap `__kernel_clock_gettime` / `__kernel_gettimeofday`.
///
/// # Safety
/// The returned [`InstalledArm64Vdso`] contains a [`VvarUpdater`] holding a raw pointer
/// into the `vvar` [`HostRegion`] allocated from `host`. Callers must ensure:
/// - `host` outlives the returned [`InstalledArm64Vdso`], and
/// - `host.release_region(vdso.vvar_region().id)` is NOT called (and the `vvar` region is
///   not mutated via another writer) while [`InstalledArm64Vdso`] is alive; tear down via
///   [`InstalledArm64Vdso::uninstall`] or [`InstalledArm64Vdso::release`].
pub unsafe fn install_arm64_vdso<H: Host, P: Platform>(
    host: &H,
    platform: &P,
    space: &P::AddressSpace,
) -> Result<InstalledArm64Vdso, VdsoInstallError> {
    let vvar_region = host.alloc_region(VDSO_PAGE_SIZE)?;
    let vdso_region = match host.alloc_region(VDSO_PAGE_SIZE) {
        Ok(r) => r,
        Err(e) => {
            let _ = host.release_region(vvar_region.id);
            return Err(e.into());
        }
    };

    if vdso_region.base == 0 {
        let _ = host.release_region(vvar_region.id);
        let _ = host.release_region(vdso_region.id);
        return Err(VvarError::NullBase.into());
    }
    if vdso_region.len < VDSO_PAGE_SIZE {
        let _ = host.release_region(vvar_region.id);
        let _ = host.release_region(vdso_region.id);
        return Err(VvarError::RegionTooSmall.into());
    }

    let image = build_arm64_vdso_image();
    // SAFETY: `vdso_region.base` was checked non-null and `vdso_region.len >= VDSO_PAGE_SIZE`,
    // pointing to freshly allocated RW memory owned by `host`.
    unsafe {
        core::ptr::copy_nonoverlapping(image.as_ptr(), vdso_region.base as *mut u8, VDSO_PAGE_SIZE);
    }

    // SAFETY: Caller guarantees `host` outlives `InstalledArm64Vdso` and `vvar_region` is
    // not released or aliased while `InstalledArm64Vdso` is alive.
    #[allow(unused_mut)]
    let mut updater = match unsafe { VvarUpdater::from_host_region(&vvar_region) } {
        Ok(u) => u,
        Err(e) => {
            let _ = host.release_region(vvar_region.id);
            let _ = host.release_region(vdso_region.id);
            return Err(e.into());
        }
    };

    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    if let Err(e) = updater.calibrate_from_host(host) {
        let _ = updater;
        let _ = host.release_region(vvar_region.id);
        let _ = host.release_region(vdso_region.id);
        return Err(e.into());
    }

    if let Err(e) = platform.map(
        space,
        GuestRange::new(ARM64_VVAR_PAGE, VDSO_PAGE_SIZE as u64),
        MapSource::Extents(ExtentRun {
            backing: BackingId(vvar_region.id.0),
            offset: 0,
            len: VDSO_PAGE_SIZE as u64,
        }),
        Prot::READ,
    ) {
        let _ = updater;
        let _ = host.release_region(vvar_region.id);
        let _ = host.release_region(vdso_region.id);
        return Err(e.into());
    }

    if let Err(e) = platform.map(
        space,
        GuestRange::new(ARM64_VDSO_PAGE, VDSO_PAGE_SIZE as u64),
        MapSource::Extents(ExtentRun {
            backing: BackingId(vdso_region.id.0),
            offset: 0,
            len: VDSO_PAGE_SIZE as u64,
        }),
        Prot::READ.union(Prot::EXEC),
    ) {
        let _ = platform.unmap(
            space,
            GuestRange::new(ARM64_VVAR_PAGE, VDSO_PAGE_SIZE as u64),
        );
        let _ = updater;
        let _ = host.release_region(vvar_region.id);
        let _ = host.release_region(vdso_region.id);
        return Err(e.into());
    }

    Ok(InstalledArm64Vdso {
        vvar_region,
        vdso_region,
        updater,
    })
}
