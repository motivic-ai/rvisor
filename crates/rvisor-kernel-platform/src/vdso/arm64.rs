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

use rvisor_kernel_abi::elf::EM_AARCH64;
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, MOV_X8_RT_SIGRETURN_INSN, SVC_0_INSN};
use rvisor_kernel_core::{Host, HostError, HostRegion, Platform, SpaceId};

pub use super::VdsoInstallError;
use super::common::{
    InstalledVdsoInner, STB_GLOBAL, VdsoElfSpec, VdsoSymSpec, build_vdso_elf64_image,
    install_vdso_common, validate_vdso_elf_spec,
};
use super::{
    VDSO_CODE_PAGE_OFFSET, VDSO_PAGE_SIZE, VDSO_VVAR_PAGE_OFFSET, VVAR_OFF_CNTVCT_BASE,
    VVAR_OFF_MONO_BASE_NS, VVAR_OFF_MULT, VVAR_OFF_REAL_BASE_NS, VVAR_OFF_SEQ, VVAR_OFF_SHIFT,
    VvarUpdater,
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

const fn arm64_vdso_text_bytes() -> [u8; TEXT_LEN] {
    let mut out = [0u8; TEXT_LEN];
    let mut i = 0;
    while i < ARM64_VDSO_TEXT_INSNS.len() {
        let b = ARM64_VDSO_TEXT_INSNS[i].to_le_bytes();
        out[i * 4] = b[0];
        out[i * 4 + 1] = b[1];
        out[i * 4 + 2] = b[2];
        out[i * 4 + 3] = b[3];
        i += 1;
    }
    out
}

const ARM64_VDSO_TEXT_BYTES: [u8; TEXT_LEN] = arm64_vdso_text_bytes();

// ============================================================================
// Arm64 ELF64 ET_DYN Image Specification (fits inside 1 × 4 KiB page)
// ============================================================================

const DYNSTR_BYTES: &[u8] = b"\0linux-vdso.so.1\0LINUX_2.6.39\0__kernel_rt_sigreturn\0__kernel_clock_gettime\0__kernel_clock_getres\0__kernel_gettimeofday\0";

const STR_OFF_SONAME: u32 = 1;
const STR_OFF_VER: u32 = 17;
const STR_OFF_RT_SIGRETURN: u32 = 30;
const STR_OFF_CLOCK_GETTIME: u32 = 52;
const STR_OFF_CLOCK_GETRES: u32 = 75;
const STR_OFF_GETTIMEOFDAY: u32 = 97;

const ARM64_VDSO_SYMBOLS: &[VdsoSymSpec] = &[
    VdsoSymSpec {
        name: SYM_RT_SIGRETURN,
        str_off: STR_OFF_RT_SIGRETURN,
        bind: STB_GLOBAL,
        text_off: TEXT_OFF_RT_SIGRETURN,
        size: TEXT_SIZE_RT_SIGRETURN,
    },
    VdsoSymSpec {
        name: SYM_CLOCK_GETTIME,
        str_off: STR_OFF_CLOCK_GETTIME,
        bind: STB_GLOBAL,
        text_off: TEXT_OFF_CLOCK_GETTIME,
        size: TEXT_SIZE_CLOCK_GETTIME,
    },
    VdsoSymSpec {
        name: SYM_CLOCK_GETRES,
        str_off: STR_OFF_CLOCK_GETRES,
        bind: STB_GLOBAL,
        text_off: TEXT_OFF_CLOCK_GETRES,
        size: TEXT_SIZE_CLOCK_GETRES,
    },
    VdsoSymSpec {
        name: SYM_GETTIMEOFDAY,
        str_off: STR_OFF_GETTIMEOFDAY,
        bind: STB_GLOBAL,
        text_off: TEXT_OFF_GETTIMEOFDAY,
        size: TEXT_SIZE_GETTIMEOFDAY,
    },
];

const ARM64_VDSO_SPEC: VdsoElfSpec<'static> = VdsoElfSpec {
    e_machine: EM_AARCH64,
    hash_off: 0x0B0,
    hash_nbucket: 7,
    dynsym_off: 0x0F0,
    dynstr_off: 0x180,
    versym_off: 0x200,
    verdef_off: 0x210,
    dynamic_off: 0x248,
    text_off: 0x300,
    shstrtab_off: 0x500,
    shdr_off: 0x580,
    soname: ARM64_VDSO_SONAME,
    version: ARM64_VDSO_VERSION,
    str_off_soname: STR_OFF_SONAME,
    str_off_ver: STR_OFF_VER,
    dynstr_bytes: DYNSTR_BYTES,
    symbols: ARM64_VDSO_SYMBOLS,
    text_bytes: &ARM64_VDSO_TEXT_BYTES,
};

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

    assert!(TEXT_OFF_RT_SIGRETURN + TEXT_SIZE_RT_SIGRETURN <= TEXT_OFF_CLOCK_GETTIME);
    assert!(TEXT_OFF_CLOCK_GETTIME + TEXT_SIZE_CLOCK_GETTIME <= TEXT_OFF_CLOCK_GETRES);
    assert!(TEXT_OFF_CLOCK_GETRES + TEXT_SIZE_CLOCK_GETRES <= TEXT_OFF_GETTIMEOFDAY);
    assert!(TEXT_OFF_GETTIMEOFDAY + TEXT_SIZE_GETTIMEOFDAY == TEXT_LEN);

    validate_vdso_elf_spec(&ARM64_VDSO_SPEC);
};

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
    build_vdso_elf64_image(&ARM64_VDSO_SPEC)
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

/// [`read_cntvct_el0`] once this PE's earlier stores are visible to every other PE
/// (`dsb ish`, as `mfence; lfence; rdtsc` on x86-64), so a vDSO reader that still saw
/// the seqlock even read an earlier counter value. A `dmb` does not order `mrs`.
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[inline]
pub fn read_cntvct_el0_after_stores() -> u64 {
    let val: u64;
    // SAFETY: `CNTVCT_EL0` is readable from EL0 on Linux arm64; `dsb` and `isb` only order.
    unsafe {
        core::arch::asm!(
            "dsb ish",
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

/// Installed arm64 vDSO + `vvar` mapping handles and warden-side [`VvarUpdater`].
///
/// Fields are encapsulated so external code cannot silently alias or prematurely
/// release the `vvar` region while `updater` holds a pointer to it. Use
/// [`Self::uninstall`] to unmap from a live address space and release both backing
/// regions, or [`Self::release`] after the guest address space has already been dropped.
pub struct InstalledArm64Vdso {
    inner: InstalledVdsoInner,
}

impl InstalledArm64Vdso {
    /// Backing [`HostRegion`] of the `vvar` data page.
    ///
    /// Callers must NOT pass `vvar_region().id` to `Host::release_region` while this
    /// [`InstalledArm64Vdso`] is alive; use [`Self::uninstall`] or [`Self::release`].
    #[inline]
    pub const fn vvar_region(&self) -> HostRegion {
        self.inner.vvar_region
    }

    /// Backing [`HostRegion`] of the ELF64 vDSO code page.
    #[inline]
    pub const fn vdso_region(&self) -> HostRegion {
        self.inner.vdso_region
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
        &self.inner.updater
    }

    /// Mutably borrow the warden-side [`VvarUpdater`] (for calibration, clone generation
    /// bumps, snapshot freezing, or syscall-fallback toggling).
    #[inline]
    pub fn updater_mut(&mut self) -> &mut VvarUpdater {
        &mut self.inner.updater
    }

    /// Unmap both `vdso` and `vvar` pages from a still-live `space`, consume `updater`,
    /// and release both backing [`HostRegion`]s back to `host`.
    pub fn uninstall<H: Host + ?Sized, P: Platform + ?Sized>(
        self,
        host: &H,
        platform: &P,
        space: SpaceId,
    ) -> Result<(), VdsoInstallError> {
        self.inner
            .uninstall(host, platform, space, ARM64_VVAR_PAGE, ARM64_VDSO_PAGE)
    }

    /// Release both backing [`HostRegion`]s back to `host` after consuming the updater.
    ///
    /// Use this when the guest address space has already been dropped; for a live
    /// address space, prefer [`Self::uninstall`].
    pub fn release(self, host: &dyn Host) -> Result<(), HostError> {
        self.inner.release(host)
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
pub unsafe fn install_arm64_vdso<H: Host, P: Platform + ?Sized>(
    host: &H,
    platform: &P,
    space: SpaceId,
) -> Result<InstalledArm64Vdso, VdsoInstallError> {
    let image = build_arm64_vdso_image();
    // SAFETY: Caller upholds the `host` lifetime and `vvar` non-aliasing invariants
    // documented on this function.
    #[allow(unused_variables)]
    let inner = unsafe {
        install_vdso_common(
            host,
            platform,
            space,
            ARM64_VVAR_PAGE,
            ARM64_VDSO_PAGE,
            &image,
            |updater| {
                #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
                updater.calibrate_from_host(host)?;
                Ok(())
            },
        )?
    };
    Ok(InstalledArm64Vdso { inner })
}
