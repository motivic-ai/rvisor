//! x86-64 (`amd64`) Linux vDSO (`linux-vdso.so.1`) ELF64 image builder,
//! hardware TSC calibration helpers, and installation helpers.
//!
//! ## Fixed Rule H2 Addresses (`X86_64_LAYOUT.vdso_reserved`)
//!
//! - `0x0000_7EFF_FFFF_0000`: `X86_64_LAYOUT.sigreturn_trampoline_page` (RX, untouched)
//! - `0x0000_7EFF_FFFF_1000`: unmapped guard page
//! - `0x0000_7EFF_FFFF_2000`: [`X86_64_VVAR_PAGE`] (RO to guest, RW to warden)
//! - `0x0000_7EFF_FFFF_3000`: [`X86_64_VDSO_PAGE`] (`AT_SYSINFO_EHDR`, RX to guest)
//!
//! All vDSO functions are position-independent, stack-free SysV AMD64 leaf
//! routines preserving all callee-saved registers (`rbx`, `rbp`, `r12`–`r15`,
//! `rsp`), touching zero XMM/FP state, and reaching `vvar` via RIP-relative
//! `lea r9, [rip + disp32]` (`vvar == vdso - 4096`).

use rvisor_kernel_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_X86_64, ET_DYN, EV_CURRENT, PF_R, PF_X, PT_DYNAMIC,
    PT_LOAD,
};
use rvisor_kernel_arch::x86_64::X86_64_LAYOUT;
use rvisor_kernel_core::{
    ExtentRun, GuestRange, Host, HostError, HostRegion, MapSource, Platform, Prot, SpaceId,
};

pub use super::VdsoInstallError;
use super::{
    VDSO_CODE_PAGE_OFFSET, VDSO_PAGE_SIZE, VDSO_VVAR_PAGE_OFFSET, VVAR_OFF_CNTVCT_BASE,
    VVAR_OFF_MONO_BASE_NS, VVAR_OFF_MULT, VVAR_OFF_REAL_BASE_NS, VVAR_OFF_SEQ, VVAR_OFF_SHIFT,
    VvarError, VvarUpdater, elf_sysv_hash, vdso_page_for_layout, vvar_page_for_layout,
};

/// Fixed guest virtual address of the read-only x86-64 `vvar` data page inside
/// [`X86_64_LAYOUT.vdso_reserved`](rvisor_kernel_arch::x86_64::X86_64_LAYOUT) (Page 2).
pub const X86_64_VVAR_PAGE: u64 =
    X86_64_LAYOUT.sigreturn_trampoline_page + VDSO_VVAR_PAGE_OFFSET * X86_64_LAYOUT.page_size;

/// Fixed guest virtual address of the read+execute x86-64 vDSO ELF64 image
/// (`AT_SYSINFO_EHDR`) inside [`X86_64_LAYOUT.vdso_reserved`](rvisor_kernel_arch::x86_64::X86_64_LAYOUT) (Page 3).
pub const X86_64_VDSO_PAGE: u64 =
    X86_64_LAYOUT.sigreturn_trampoline_page + VDSO_CODE_PAGE_OFFSET * X86_64_LAYOUT.page_size;

/// Shared object name advertised in `DT_SONAME`.
pub const X86_64_VDSO_SONAME: &str = "linux-vdso.so.1";

/// GNU symbol version tag matching Linux x86-64 vDSO (`arch/x86/entry/vdso/vdso.lds.S`).
pub const X86_64_VDSO_VERSION: &str = "LINUX_2.6";

/// Exported global and weak alias vDSO symbol names (matching Linux x86-64 vDSO).
pub const SYM_VDSO_CLOCK_GETTIME: &str = "__vdso_clock_gettime";
pub const SYM_CLOCK_GETTIME: &str = "clock_gettime";
pub const SYM_VDSO_GETTIMEOFDAY: &str = "__vdso_gettimeofday";
pub const SYM_GETTIMEOFDAY: &str = "gettimeofday";
pub const SYM_VDSO_TIME: &str = "__vdso_time";
pub const SYM_TIME: &str = "time";
pub const SYM_VDSO_CLOCK_GETRES: &str = "__vdso_clock_getres";
pub const SYM_CLOCK_GETRES: &str = "clock_getres";

const _: () = {
    assert!(X86_64_VVAR_PAGE == 0x0000_7EFF_FFFF_2000);
    assert!(X86_64_VDSO_PAGE == 0x0000_7EFF_FFFF_3000);
    assert!(matches!(
        vvar_page_for_layout(&X86_64_LAYOUT),
        Some(addr) if addr == X86_64_VVAR_PAGE
    ));
    assert!(matches!(
        vdso_page_for_layout(&X86_64_LAYOUT),
        Some(addr) if addr == X86_64_VDSO_PAGE
    ));
    assert!(X86_64_VDSO_PAGE - X86_64_VVAR_PAGE == X86_64_LAYOUT.page_size);
    assert!(
        X86_64_LAYOUT
            .vdso_reserved
            .contains_range(X86_64_VVAR_PAGE, X86_64_LAYOUT.page_size)
    );
    assert!(
        X86_64_LAYOUT
            .vdso_reserved
            .contains_range(X86_64_VDSO_PAGE, X86_64_LAYOUT.page_size)
    );
    // Verify VvarData field offsets baked into the x86-64 vDSO machine code.
    assert!(VVAR_OFF_SEQ == 0x00);
    assert!(VVAR_OFF_CNTVCT_BASE == 0x08);
    assert!(VVAR_OFF_MONO_BASE_NS == 0x10);
    assert!(VVAR_OFF_REAL_BASE_NS == 0x18);
    assert!(VVAR_OFF_MULT == 0x20);
    assert!(VVAR_OFF_SHIFT == 0x24);
};

// ============================================================================
// Verified x86-64 vDSO `.text` machine code (521 bytes, 16-byte function alignment)
//
// Assembled and verified with GNU `as --64` + `objdump -d -r -M intel` (0 relocations).
// All functions are stack-free SysV AMD64 leaf routines touching only caller-saved
// registers (`rax, rcx, rdx, r8..r11`), preserving `rdi, rsi` intact on all syscall
// fallback paths, and reaching `vvar` via RIP-relative `lea r9, [rip + disp32]`
// targeting `vdso_base - 0x1000` (with `TEXT_OFF = 0x400`).
// ============================================================================

/// Offset and byte size of `__vdso_clock_gettime` / `clock_gettime` within `.text`.
const TEXT_OFF_CLOCK_GETTIME: usize = 0x000;
const TEXT_SIZE_CLOCK_GETTIME: usize = 0x09E;

/// Offset and byte size of `__vdso_gettimeofday` / `gettimeofday` within `.text`.
const TEXT_OFF_GETTIMEOFDAY: usize = 0x0A0;
const TEXT_SIZE_GETTIMEOFDAY: usize = 0x094;

/// Offset and byte size of `__vdso_time` / `time` within `.text`.
const TEXT_OFF_TIME: usize = 0x140;
const TEXT_SIZE_TIME: usize = 0x077;

/// Offset and byte size of `__vdso_clock_getres` / `clock_getres` within `.text`.
const TEXT_OFF_CLOCK_GETRES: usize = 0x1C0;
const TEXT_SIZE_CLOCK_GETRES: usize = 0x049;

/// Verified x86-64 machine code stream for `.text` (521 bytes, placed at `TEXT_OFF = 0x400`).
#[rustfmt::skip]
const X86_64_VDSO_TEXT_BYTES: [u8; 521] = [
    // ---- 0x000: __vdso_clock_gettime(int clk_id [edi], struct timespec *tp [rsi]) ----
    0x48, 0x85, 0xF6,                         // 0x000: test   rsi, rsi
    0x74, 0x13,                               // 0x003: jz     +0x13 (.Lgt_fallback = 0x018)
    0x83, 0xFF, 0x01,                         // 0x005: cmp    edi, 1 (CLOCK_MONOTONIC)
    0x74, 0x16,                               // 0x008: je     +0x16 (.Lgt_mono = 0x020)
    0x85, 0xFF,                               // 0x00a: test   edi, edi (CLOCK_REALTIME = 0)
    0x74, 0x1A,                               // 0x00c: jz     +0x1a (.Lgt_real = 0x028)
    0x83, 0xFF, 0x06,                         // 0x00e: cmp    edi, 6 (CLOCK_MONOTONIC_COARSE)
    0x74, 0x0D,                               // 0x011: je     +0x0d (.Lgt_mono = 0x020)
    0x83, 0xFF, 0x05,                         // 0x013: cmp    edi, 5 (CLOCK_REALTIME_COARSE)
    0x74, 0x10,                               // 0x016: je     +0x10 (.Lgt_real = 0x028)
    // .Lgt_fallback (0x018):
    0xB8, 0xE4, 0x00, 0x00, 0x00,             // 0x018: mov    eax, 228 (SYS_clock_gettime)
    0x0F, 0x05,                               // 0x01d: syscall
    0xC3,                                     // 0x01f: ret
    // .Lgt_mono (0x020):
    0x41, 0xBB, 0x10, 0x00, 0x00, 0x00,       // 0x020: mov    r11d, 0x10 (mono_base_ns)
    0xEB, 0x06,                               // 0x026: jmp    +0x06 (.Lgt_read = 0x02e)
    // .Lgt_real (0x028):
    0x41, 0xBB, 0x18, 0x00, 0x00, 0x00,       // 0x028: mov    r11d, 0x18 (real_base_ns)
    // .Lgt_read (0x02e):
    0x4C, 0x8D, 0x0D, 0xCB, 0xEB, 0xFF, 0xFF, // 0x02e: lea    r9, [rip - 0x1435] (vvar = vdso - 0x1000)
    // .Lgt_retry (0x035):
    0x45, 0x8B, 0x01,                         // 0x035: mov    r8d, [r9]              (seq1)
    0x41, 0xF6, 0xC0, 0x01,                   // 0x038: test   r8b, 1
    0x75, 0x5C,                               // 0x03c: jnz    +0x5c (.Lgt_pause = 0x09a)
    0x45, 0x8B, 0x51, 0x20,                   // 0x03e: mov    r10d, [r9 + 0x20]      (mult)
    0x45, 0x85, 0xD2,                         // 0x042: test   r10d, r10d
    0x74, 0xD1,                               // 0x045: jz     -0x2f (.Lgt_fallback = 0x018; before rdtsc!)
    0x41, 0x8B, 0x49, 0x24,                   // 0x047: mov    ecx, [r9 + 0x24]       (shift)
    0x8D, 0x41, 0xFF,                         // 0x04b: lea    eax, [rcx - 1]
    0x83, 0xF8, 0x3E,                         // 0x04e: cmp    eax, 62                (require 1 <= shift <= 63)
    0x77, 0xC5,                               // 0x051: ja     -0x3b (.Lgt_fallback = 0x018)
    0x0F, 0xAE, 0xE8,                         // 0x053: lfence                        (serialize before rdtsc)
    0x0F, 0x31,                               // 0x056: rdtsc
    0x48, 0xC1, 0xE2, 0x20,                   // 0x058: shl    rdx, 32
    0x48, 0x09, 0xD0,                         // 0x05c: or     rax, rdx               (64-bit tsc)
    0x49, 0x2B, 0x41, 0x08,                   // 0x05f: sub    rax, [r9 + 0x08]       (tsc - cntvct_base)
    0xBA, 0x00, 0x00, 0x00, 0x00,             // 0x063: mov    edx, 0                 (preserves CF)
    0x48, 0x0F, 0x42, 0xC2,                   // 0x068: cmovb  rax, rdx               (clamp negative delta to 0)
    0x4B, 0x8B, 0x14, 0x19,                   // 0x06c: mov    rdx, [r9 + r11]        (mono_base_ns or real_base_ns)
    0x0F, 0xAE, 0xE8,                         // 0x070: lfence                        (serialize rdtsc & loads before seq2)
    0x45, 0x39, 0x01,                         // 0x073: cmp    [r9], r8d              (seq2 == seq1?)
    0x75, 0xBD,                               // 0x076: jne    -0x43 (.Lgt_retry = 0x035)
    // 128-bit ((delta * mult) >> shift) + base_ns, divided by 1_000_000_000
    0x49, 0x89, 0xD0,                         // 0x078: mov    r8, rdx                (base_ns)
    0x49, 0xF7, 0xE2,                         // 0x07b: mul    r10                    (rdx:rax = delta * mult)
    0x48, 0x0F, 0xAD, 0xD0,                   // 0x07e: shrd   rax, rdx, cl           (elapsed_ns)
    0x4C, 0x01, 0xC0,                         // 0x082: add    rax, r8                (total_ns)
    0x41, 0xBB, 0x00, 0xCA, 0x9A, 0x3B,       // 0x085: mov    r11d, 1_000_000_000
    0x31, 0xD2,                               // 0x08b: xor    edx, edx
    0x49, 0xF7, 0xF3,                         // 0x08d: div    r11                    (rax = tv_sec, rdx = tv_nsec)
    0x48, 0x89, 0x06,                         // 0x090: mov    [rsi], rax
    0x48, 0x89, 0x56, 0x08,                   // 0x093: mov    [rsi + 8], rdx
    0x31, 0xC0,                               // 0x097: xor    eax, eax
    0xC3,                                     // 0x099: ret
    // .Lgt_pause (0x09a):
    0xF3, 0x90,                               // 0x09a: pause
    0xEB, 0x97,                               // 0x09c: jmp    -0x69 (.Lgt_retry = 0x035)
    0xCC, 0xCC,                               // 0x09e: int3 alignment padding

    // ---- 0x0A0: __vdso_gettimeofday(struct timeval *tv [rdi], struct timezone *tz [rsi]) ----
    0x48, 0x85, 0xFF,                         // 0x0a0: test   rdi, rdi
    0x74, 0x74,                               // 0x0a3: jz     +0x74 (.Lgtod_tz_only = 0x119)
    0x4C, 0x8D, 0x0D, 0x54, 0xEB, 0xFF, 0xFF, // 0x0a5: lea    r9, [rip - 0x14ac] (vvar = vdso - 0x1000)
    // .Lgtod_retry (0x0ac):
    0x45, 0x8B, 0x01,                         // 0x0ac: mov    r8d, [r9]
    0x41, 0xF6, 0xC0, 0x01,                   // 0x0af: test   r8b, 1
    0x75, 0x73,                               // 0x0b3: jnz    +0x73 (.Lgtod_pause = 0x128)
    0x45, 0x8B, 0x51, 0x20,                   // 0x0b5: mov    r10d, [r9 + 0x20]      (mult)
    0x45, 0x85, 0xD2,                         // 0x0b9: test   r10d, r10d
    0x74, 0x6E,                               // 0x0bc: jz     +0x6e (.Lgtod_fallback = 0x12c)
    0x41, 0x8B, 0x49, 0x24,                   // 0x0be: mov    ecx, [r9 + 0x24]       (shift)
    0x8D, 0x41, 0xFF,                         // 0x0c2: lea    eax, [rcx - 1]
    0x83, 0xF8, 0x3E,                         // 0x0c5: cmp    eax, 62
    0x77, 0x62,                               // 0x0c8: ja     +0x62 (.Lgtod_fallback = 0x12c)
    0x0F, 0xAE, 0xE8,                         // 0x0ca: lfence
    0x0F, 0x31,                               // 0x0cd: rdtsc
    0x48, 0xC1, 0xE2, 0x20,                   // 0x0cf: shl    rdx, 32
    0x48, 0x09, 0xD0,                         // 0x0d3: or     rax, rdx
    0x49, 0x2B, 0x41, 0x08,                   // 0x0d6: sub    rax, [r9 + 0x08]
    0xBA, 0x00, 0x00, 0x00, 0x00,             // 0x0da: mov    edx, 0
    0x48, 0x0F, 0x42, 0xC2,                   // 0x0df: cmovb  rax, rdx
    0x49, 0x8B, 0x51, 0x18,                   // 0x0e3: mov    rdx, [r9 + 0x18]       (real_base_ns)
    0x0F, 0xAE, 0xE8,                         // 0x0e7: lfence
    0x45, 0x39, 0x01,                         // 0x0ea: cmp    [r9], r8d
    0x75, 0xBD,                               // 0x0ed: jne    -0x43 (.Lgtod_retry = 0x0ac)
    0x49, 0x89, 0xD0,                         // 0x0ef: mov    r8, rdx
    0x49, 0xF7, 0xE2,                         // 0x0f2: mul    r10
    0x48, 0x0F, 0xAD, 0xD0,                   // 0x0f5: shrd   rax, rdx, cl
    0x4C, 0x01, 0xC0,                         // 0x0f9: add    rax, r8
    0x41, 0xBB, 0x00, 0xCA, 0x9A, 0x3B,       // 0x0fc: mov    r11d, 1_000_000_000
    0x31, 0xD2,                               // 0x102: xor    edx, edx
    0x49, 0xF7, 0xF3,                         // 0x104: div    r11                    (rax = tv_sec, rdx = tv_nsec)
    0x48, 0x89, 0x07,                         // 0x107: mov    [rdi], rax
    0x89, 0xD0,                               // 0x10a: mov    eax, edx
    0x31, 0xD2,                               // 0x10c: xor    edx, edx
    0xB9, 0xE8, 0x03, 0x00, 0x00,             // 0x10e: mov    ecx, 1000
    0xF7, 0xF1,                               // 0x113: div    ecx                    (eax = tv_usec, zero-ext to rax)
    0x48, 0x89, 0x47, 0x08,                   // 0x115: mov    [rdi + 8], rax
    // .Lgtod_tz_only (0x119):
    0x48, 0x85, 0xF6,                         // 0x119: test   rsi, rsi
    0x74, 0x07,                               // 0x11c: jz     +0x07 (.Lgtod_ok = 0x125)
    0x48, 0xC7, 0x06, 0x00, 0x00, 0x00, 0x00, // 0x11e: mov    qword ptr [rsi], 0     (UTC tz = {0, 0})
    // .Lgtod_ok (0x125):
    0x31, 0xC0,                               // 0x125: xor    eax, eax
    0xC3,                                     // 0x127: ret
    // .Lgtod_pause (0x128):
    0xF3, 0x90,                               // 0x128: pause
    0xEB, 0x80,                               // 0x12a: jmp    -0x80 (.Lgtod_retry = 0x0ac)
    // .Lgtod_fallback (0x12c):
    0xB8, 0x60, 0x00, 0x00, 0x00,             // 0x12c: mov    eax, 96 (SYS_gettimeofday)
    0x0F, 0x05,                               // 0x131: syscall
    0xC3,                                     // 0x133: ret
    0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC,       // 0x134: int3 alignment padding
    0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC,

    // ---- 0x140: __vdso_time(time_t *tloc [rdi]) ----
    0x4C, 0x8D, 0x0D, 0xB9, 0xEA, 0xFF, 0xFF, // 0x140: lea    r9, [rip - 0x1547] (vvar = vdso - 0x1000)
    // .Ltime_retry (0x147):
    0x45, 0x8B, 0x01,                         // 0x147: mov    r8d, [r9]
    0x41, 0xF6, 0xC0, 0x01,                   // 0x14a: test   r8b, 1
    0x75, 0x5B,                               // 0x14e: jnz    +0x5b (.Ltime_pause = 0x1ab)
    0x45, 0x8B, 0x51, 0x20,                   // 0x150: mov    r10d, [r9 + 0x20]      (mult)
    0x45, 0x85, 0xD2,                         // 0x154: test   r10d, r10d
    0x74, 0x56,                               // 0x157: jz     +0x56 (.Ltime_fallback = 0x1af)
    0x41, 0x8B, 0x49, 0x24,                   // 0x159: mov    ecx, [r9 + 0x24]       (shift)
    0x8D, 0x41, 0xFF,                         // 0x15d: lea    eax, [rcx - 1]
    0x83, 0xF8, 0x3E,                         // 0x160: cmp    eax, 62
    0x77, 0x4A,                               // 0x163: ja     +0x4a (.Ltime_fallback = 0x1af)
    0x0F, 0xAE, 0xE8,                         // 0x165: lfence
    0x0F, 0x31,                               // 0x168: rdtsc
    0x48, 0xC1, 0xE2, 0x20,                   // 0x16a: shl    rdx, 32
    0x48, 0x09, 0xD0,                         // 0x16e: or     rax, rdx
    0x49, 0x2B, 0x41, 0x08,                   // 0x171: sub    rax, [r9 + 0x08]
    0xBA, 0x00, 0x00, 0x00, 0x00,             // 0x175: mov    edx, 0
    0x48, 0x0F, 0x42, 0xC2,                   // 0x17a: cmovb  rax, rdx
    0x49, 0x8B, 0x51, 0x18,                   // 0x17e: mov    rdx, [r9 + 0x18]       (real_base_ns)
    0x0F, 0xAE, 0xE8,                         // 0x182: lfence
    0x45, 0x39, 0x01,                         // 0x185: cmp    [r9], r8d
    0x75, 0xBD,                               // 0x188: jne    -0x43 (.Ltime_retry = 0x147)
    0x49, 0x89, 0xD0,                         // 0x18a: mov    r8, rdx
    0x49, 0xF7, 0xE2,                         // 0x18d: mul    r10
    0x48, 0x0F, 0xAD, 0xD0,                   // 0x190: shrd   rax, rdx, cl
    0x4C, 0x01, 0xC0,                         // 0x194: add    rax, r8
    0x41, 0xBB, 0x00, 0xCA, 0x9A, 0x3B,       // 0x197: mov    r11d, 1_000_000_000
    0x31, 0xD2,                               // 0x19d: xor    edx, edx
    0x49, 0xF7, 0xF3,                         // 0x19f: div    r11                    (rax = tv_sec)
    0x48, 0x85, 0xFF,                         // 0x1a2: test   rdi, rdi
    0x74, 0x03,                               // 0x1a5: jz     +0x03 (.Ltime_ret = 0x1aa)
    0x48, 0x89, 0x07,                         // 0x1a7: mov    [rdi], rax
    // .Ltime_ret (0x1aa):
    0xC3,                                     // 0x1aa: ret
    // .Ltime_pause (0x1ab):
    0xF3, 0x90,                               // 0x1ab: pause
    0xEB, 0x98,                               // 0x1ad: jmp    -0x68 (.Ltime_retry = 0x147)
    // .Ltime_fallback (0x1af):
    0xB8, 0xC9, 0x00, 0x00, 0x00,             // 0x1af: mov    eax, 201 (SYS_time)
    0x0F, 0x05,                               // 0x1b4: syscall
    0xC3,                                     // 0x1b6: ret
    0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC,       // 0x1b7: int3 alignment padding
    0xCC, 0xCC, 0xCC,

    // ---- 0x1C0: __vdso_clock_getres(int clk_id [edi], struct timespec *res [rsi]) ----
    0x83, 0xFF, 0x01,                         // 0x1c0: cmp    edi, 1 (CLOCK_MONOTONIC)
    0x74, 0x16,                               // 0x1c3: je     +0x16 (.Lgr_hr = 0x1db)
    0x85, 0xFF,                               // 0x1c5: test   edi, edi (CLOCK_REALTIME = 0)
    0x74, 0x12,                               // 0x1c7: jz     +0x12 (.Lgr_hr = 0x1db)
    0x83, 0xFF, 0x06,                         // 0x1c9: cmp    edi, 6 (CLOCK_MONOTONIC_COARSE)
    0x74, 0x24,                               // 0x1cc: je     +0x24 (.Lgr_coarse = 0x1f2)
    0x83, 0xFF, 0x05,                         // 0x1ce: cmp    edi, 5 (CLOCK_REALTIME_COARSE)
    0x74, 0x1F,                               // 0x1d1: je     +0x1f (.Lgr_coarse = 0x1f2)
    0xB8, 0xE5, 0x00, 0x00, 0x00,             // 0x1d3: mov    eax, 229 (SYS_clock_getres)
    0x0F, 0x05,                               // 0x1d8: syscall
    0xC3,                                     // 0x1da: ret
    // .Lgr_hr (0x1db):
    0x48, 0x85, 0xF6,                         // 0x1db: test   rsi, rsi
    0x74, 0x26,                               // 0x1de: jz     +0x26 (.Lgr_ok = 0x206)
    0x48, 0xC7, 0x06, 0x00, 0x00, 0x00, 0x00, // 0x1e0: mov    qword ptr [rsi], 0
    0x48, 0xC7, 0x46, 0x08, 0x01, 0x00, 0x00, 0x00, // 0x1e7: mov qword ptr [rsi + 8], 1
    0x31, 0xC0,                               // 0x1ef: xor    eax, eax
    0xC3,                                     // 0x1f1: ret
    // .Lgr_coarse (0x1f2):
    0x48, 0x85, 0xF6,                         // 0x1f2: test   rsi, rsi
    0x74, 0x0F,                               // 0x1f5: jz     +0x0f (.Lgr_ok = 0x206)
    0x48, 0xC7, 0x06, 0x00, 0x00, 0x00, 0x00, // 0x1f7: mov    qword ptr [rsi], 0
    0x48, 0xC7, 0x46, 0x08, 0x40, 0x42, 0x0F, 0x00, // 0x1fe: mov qword ptr [rsi + 8], 1_000_000
    // .Lgr_ok (0x206):
    0x31, 0xC0,                               // 0x206: xor    eax, eax
    0xC3,                                     // 0x208: ret
];

const TEXT_LEN: usize = X86_64_VDSO_TEXT_BYTES.len();

// ============================================================================
// ELF64 ET_DYN Image Layout (fits inside 1 × 4 KiB page)
// ============================================================================

const EHDR_OFF: usize = 0x000;
const EHDR_SIZE: usize = 64;

const PHDR_OFF: usize = 0x040;
const PHDR_SIZE: usize = 56;
const PHDR_COUNT: usize = 2; // PT_LOAD, PT_DYNAMIC

const HASH_OFF: usize = 0x0B0;
const HASH_NBUCKET: usize = 11;
const DYNSYM_COUNT: usize = 10; // UND, LINUX_2.6, 4 __vdso_* globals + 4 weak aliases
const HASH_SIZE: usize = (2 + HASH_NBUCKET + DYNSYM_COUNT) * 4; // 92 bytes (0x0B0..0x10C)

const DYNSYM_OFF: usize = 0x110; // 8-byte aligned
const DYNSYM_ENTSIZE: usize = 24;
const DYNSYM_SIZE: usize = DYNSYM_COUNT * DYNSYM_ENTSIZE; // 240 bytes (0x110..0x200)

const DYNSTR_BYTES: &[u8] = b"\0linux-vdso.so.1\0LINUX_2.6\0__vdso_clock_gettime\0clock_gettime\0__vdso_gettimeofday\0gettimeofday\0__vdso_time\0time\0__vdso_clock_getres\0clock_getres\0";
const DYNSTR_OFF: usize = 0x200;
const DYNSTR_SIZE: usize = DYNSTR_BYTES.len(); // 145 bytes (0x200..0x291)

const STR_OFF_SONAME: u32 = 1;
const STR_OFF_VER: u32 = 17;
const STR_OFF_VDSO_CLOCK_GETTIME: u32 = 27;
const STR_OFF_CLOCK_GETTIME: u32 = 48;
const STR_OFF_VDSO_GETTIMEOFDAY: u32 = 62;
const STR_OFF_GETTIMEOFDAY: u32 = 82;
const STR_OFF_VDSO_TIME: u32 = 95;
const STR_OFF_TIME: u32 = 107;
const STR_OFF_VDSO_CLOCK_GETRES: u32 = 112;
const STR_OFF_CLOCK_GETRES: u32 = 132;

const VERSYM_OFF: usize = 0x2A0; // 2-byte aligned
const VERSYM_SIZE: usize = DYNSYM_COUNT * 2; // 20 bytes (0x2A0..0x2B4)

const VERDEF_OFF: usize = 0x2B8; // 8-byte aligned
const VERDEF_SIZE: usize = 56; // 2 * (20-byte Verdef + 8-byte Verdaux) (0x2B8..0x2F0)

const DYNAMIC_OFF: usize = 0x2F0; // 8-byte aligned
const DYNAMIC_COUNT: usize = 11;
const DYNAMIC_SIZE: usize = DYNAMIC_COUNT * 16; // 176 bytes (0x2F0..0x3A0)

const TEXT_OFF: usize = 0x400; // 64-byte aligned (0x400..0x609)

const SHSTRTAB_BYTES: &[u8] =
    b"\0.hash\0.dynsym\0.dynstr\0.gnu.version\0.gnu.version_d\0.dynamic\0.text\0.shstrtab\0";
const SHSTRTAB_OFF: usize = 0x700;
const SHSTRTAB_SIZE: usize = SHSTRTAB_BYTES.len(); // 76 bytes (0x700..0x74C)

const SHNAME_HASH: u32 = 1;
const SHNAME_DYNSYM: u32 = 7;
const SHNAME_DYNSTR: u32 = 15;
const SHNAME_VERSYM: u32 = 23;
const SHNAME_VERDEF: u32 = 36;
const SHNAME_DYNAMIC: u32 = 51;
const SHNAME_TEXT: u32 = 60;
const SHNAME_SHSTRTAB: u32 = 66;

const SHDR_OFF: usize = 0x780; // 8-byte aligned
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
const STB_WEAK: u8 = 2;
const STT_OBJECT: u8 = 1;
const STT_FUNC: u8 = 2;
const VER_FLG_BASE: u16 = 1;

const fn assert_cstr_at(table: &[u8], off: u32, expected: &[u8]) {
    let start = off as usize;
    assert!(start > 0 && table[start - 1] == 0);
    let mut i = 0;
    while i < expected.len() {
        assert!(table[start + i] == expected[i]);
        i += 1;
    }
    assert!(table[start + expected.len()] == 0);
}

const fn assert_lea_r9_vvar(text_off_in_code: usize) {
    // Expect `4C 8D 0D <disp32>` (`lea r9, [rip + disp32]`) targeting `-VDSO_PAGE_SIZE`.
    assert!(X86_64_VDSO_TEXT_BYTES[text_off_in_code] == 0x4C);
    assert!(X86_64_VDSO_TEXT_BYTES[text_off_in_code + 1] == 0x8D);
    assert!(X86_64_VDSO_TEXT_BYTES[text_off_in_code + 2] == 0x0D);
    let disp = i32::from_le_bytes([
        X86_64_VDSO_TEXT_BYTES[text_off_in_code + 3],
        X86_64_VDSO_TEXT_BYTES[text_off_in_code + 4],
        X86_64_VDSO_TEXT_BYTES[text_off_in_code + 5],
        X86_64_VDSO_TEXT_BYTES[text_off_in_code + 6],
    ]) as i64;
    let next_rip_in_image = (TEXT_OFF + text_off_in_code + 7) as i64;
    assert!(next_rip_in_image + disp == -(VDSO_PAGE_SIZE as i64));
}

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

    assert!(TEXT_OFF_CLOCK_GETTIME + TEXT_SIZE_CLOCK_GETTIME <= TEXT_OFF_GETTIMEOFDAY);
    assert!(TEXT_OFF_GETTIMEOFDAY + TEXT_SIZE_GETTIMEOFDAY <= TEXT_OFF_TIME);
    assert!(TEXT_OFF_TIME + TEXT_SIZE_TIME <= TEXT_OFF_CLOCK_GETRES);
    assert!(TEXT_OFF_CLOCK_GETRES + TEXT_SIZE_CLOCK_GETRES == TEXT_LEN);

    // Verify every RIP-relative `lea r9, [rip + disp32]` lands on `vdso_base - 4096`.
    assert_lea_r9_vvar(0x02E);
    assert_lea_r9_vvar(0x0A5);
    assert_lea_r9_vvar(0x140);

    // Verify exact `.dynstr` and `.shstrtab` offsets and NUL terminators.
    assert_cstr_at(DYNSTR_BYTES, STR_OFF_SONAME, X86_64_VDSO_SONAME.as_bytes());
    assert_cstr_at(DYNSTR_BYTES, STR_OFF_VER, X86_64_VDSO_VERSION.as_bytes());
    assert_cstr_at(
        DYNSTR_BYTES,
        STR_OFF_VDSO_CLOCK_GETTIME,
        SYM_VDSO_CLOCK_GETTIME.as_bytes(),
    );
    assert_cstr_at(
        DYNSTR_BYTES,
        STR_OFF_CLOCK_GETTIME,
        SYM_CLOCK_GETTIME.as_bytes(),
    );
    assert_cstr_at(
        DYNSTR_BYTES,
        STR_OFF_VDSO_GETTIMEOFDAY,
        SYM_VDSO_GETTIMEOFDAY.as_bytes(),
    );
    assert_cstr_at(
        DYNSTR_BYTES,
        STR_OFF_GETTIMEOFDAY,
        SYM_GETTIMEOFDAY.as_bytes(),
    );
    assert_cstr_at(DYNSTR_BYTES, STR_OFF_VDSO_TIME, SYM_VDSO_TIME.as_bytes());
    assert_cstr_at(DYNSTR_BYTES, STR_OFF_TIME, SYM_TIME.as_bytes());
    assert_cstr_at(
        DYNSTR_BYTES,
        STR_OFF_VDSO_CLOCK_GETRES,
        SYM_VDSO_CLOCK_GETRES.as_bytes(),
    );
    assert_cstr_at(
        DYNSTR_BYTES,
        STR_OFF_CLOCK_GETRES,
        SYM_CLOCK_GETRES.as_bytes(),
    );

    assert_cstr_at(SHSTRTAB_BYTES, SHNAME_HASH, b".hash");
    assert_cstr_at(SHSTRTAB_BYTES, SHNAME_DYNSYM, b".dynsym");
    assert_cstr_at(SHSTRTAB_BYTES, SHNAME_DYNSTR, b".dynstr");
    assert_cstr_at(SHSTRTAB_BYTES, SHNAME_VERSYM, b".gnu.version");
    assert_cstr_at(SHSTRTAB_BYTES, SHNAME_VERDEF, b".gnu.version_d");
    assert_cstr_at(SHSTRTAB_BYTES, SHNAME_DYNAMIC, b".dynamic");
    assert_cstr_at(SHSTRTAB_BYTES, SHNAME_TEXT, b".text");
    assert_cstr_at(SHSTRTAB_BYTES, SHNAME_SHSTRTAB, b".shstrtab");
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

/// Build the complete 4 KiB x86-64 Linux vDSO (`linux-vdso.so.1`) ELF64 `ET_DYN` image.
///
/// Exports (all versioned `@@LINUX_2.6`):
/// - `__vdso_clock_gettime` (global) and `clock_gettime` (weak alias)
/// - `__vdso_gettimeofday` (global) and `gettimeofday` (weak alias)
/// - `__vdso_time` (global) and `time` (weak alias)
/// - `__vdso_clock_getres` (global) and `clock_getres` (weak alias)
///
/// Zero external dependencies and deterministic across all host platforms.
pub const fn build_x86_64_vdso_image() -> [u8; VDSO_PAGE_SIZE] {
    let mut img = [0u8; VDSO_PAGE_SIZE];

    // 1. Elf64_Ehdr (0x000..0x040)
    copy_bytes(&mut img, 0, &ELF_MAGIC);
    img[4] = ELFCLASS64;
    img[5] = ELFDATA2LSB;
    img[6] = EV_CURRENT;
    img[7] = 0; // ELFOSABI_NONE (System V)
    put_u16(&mut img, 16, ET_DYN);
    put_u16(&mut img, 18, EM_X86_64);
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

    // 3. SysV ELF `.hash` table (0x0B0..0x10C)
    let mut buckets = [0u32; HASH_NBUCKET];
    let mut chains = [0u32; DYNSYM_COUNT];
    let sym_names: [&[u8]; DYNSYM_COUNT] = [
        b"",
        X86_64_VDSO_VERSION.as_bytes(),
        SYM_VDSO_CLOCK_GETTIME.as_bytes(),
        SYM_CLOCK_GETTIME.as_bytes(),
        SYM_VDSO_GETTIMEOFDAY.as_bytes(),
        SYM_GETTIMEOFDAY.as_bytes(),
        SYM_VDSO_TIME.as_bytes(),
        SYM_TIME.as_bytes(),
        SYM_VDSO_CLOCK_GETRES.as_bytes(),
        SYM_CLOCK_GETRES.as_bytes(),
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

    // 4. `.dynsym` (0x110..0x200)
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
        STR_OFF_VDSO_CLOCK_GETTIME,
        (STB_GLOBAL << 4) | STT_FUNC,
        SHNDX_TEXT,
        (TEXT_OFF + TEXT_OFF_CLOCK_GETTIME) as u64,
        TEXT_SIZE_CLOCK_GETTIME as u64,
    );
    put_sym(
        &mut img,
        3,
        STR_OFF_CLOCK_GETTIME,
        (STB_WEAK << 4) | STT_FUNC,
        SHNDX_TEXT,
        (TEXT_OFF + TEXT_OFF_CLOCK_GETTIME) as u64,
        TEXT_SIZE_CLOCK_GETTIME as u64,
    );
    put_sym(
        &mut img,
        4,
        STR_OFF_VDSO_GETTIMEOFDAY,
        (STB_GLOBAL << 4) | STT_FUNC,
        SHNDX_TEXT,
        (TEXT_OFF + TEXT_OFF_GETTIMEOFDAY) as u64,
        TEXT_SIZE_GETTIMEOFDAY as u64,
    );
    put_sym(
        &mut img,
        5,
        STR_OFF_GETTIMEOFDAY,
        (STB_WEAK << 4) | STT_FUNC,
        SHNDX_TEXT,
        (TEXT_OFF + TEXT_OFF_GETTIMEOFDAY) as u64,
        TEXT_SIZE_GETTIMEOFDAY as u64,
    );
    put_sym(
        &mut img,
        6,
        STR_OFF_VDSO_TIME,
        (STB_GLOBAL << 4) | STT_FUNC,
        SHNDX_TEXT,
        (TEXT_OFF + TEXT_OFF_TIME) as u64,
        TEXT_SIZE_TIME as u64,
    );
    put_sym(
        &mut img,
        7,
        STR_OFF_TIME,
        (STB_WEAK << 4) | STT_FUNC,
        SHNDX_TEXT,
        (TEXT_OFF + TEXT_OFF_TIME) as u64,
        TEXT_SIZE_TIME as u64,
    );
    put_sym(
        &mut img,
        8,
        STR_OFF_VDSO_CLOCK_GETRES,
        (STB_GLOBAL << 4) | STT_FUNC,
        SHNDX_TEXT,
        (TEXT_OFF + TEXT_OFF_CLOCK_GETRES) as u64,
        TEXT_SIZE_CLOCK_GETRES as u64,
    );
    put_sym(
        &mut img,
        9,
        STR_OFF_CLOCK_GETRES,
        (STB_WEAK << 4) | STT_FUNC,
        SHNDX_TEXT,
        (TEXT_OFF + TEXT_OFF_CLOCK_GETRES) as u64,
        TEXT_SIZE_CLOCK_GETRES as u64,
    );

    // 5. `.dynstr` (0x200..0x291)
    copy_bytes(&mut img, DYNSTR_OFF, DYNSTR_BYTES);

    // 6. `.gnu.version` (0x2A0..0x2B4): index 0 = local (0), indices 1..9 = LINUX_2.6 (2)
    put_u16(&mut img, VERSYM_OFF, 0);
    let mut vi = 1usize;
    while vi < DYNSYM_COUNT {
        put_u16(&mut img, VERSYM_OFF + vi * 2, 2);
        vi += 1;
    }

    // 7. `.gnu.version_d` (0x2B8..0x2F0): base "linux-vdso.so.1" (ndx 1) + "LINUX_2.6" (ndx 2)
    put_u16(&mut img, VERDEF_OFF, 1); // vd_version
    put_u16(&mut img, VERDEF_OFF + 2, VER_FLG_BASE); // vd_flags
    put_u16(&mut img, VERDEF_OFF + 4, 1); // vd_ndx
    put_u16(&mut img, VERDEF_OFF + 6, 1); // vd_cnt
    put_u32(
        &mut img,
        VERDEF_OFF + 8,
        elf_sysv_hash(X86_64_VDSO_SONAME.as_bytes()),
    ); // vd_hash
    put_u32(&mut img, VERDEF_OFF + 12, 20); // vd_aux
    put_u32(&mut img, VERDEF_OFF + 16, 28); // vd_next
    put_u32(&mut img, VERDEF_OFF + 20, STR_OFF_SONAME); // vda_name
    put_u32(&mut img, VERDEF_OFF + 24, 0); // vda_next

    let vd1 = VERDEF_OFF + 28;
    put_u16(&mut img, vd1, 1); // vd_version
    put_u16(&mut img, vd1 + 2, 0); // vd_flags
    put_u16(&mut img, vd1 + 4, 2); // vd_ndx
    put_u16(&mut img, vd1 + 6, 1); // vd_cnt
    put_u32(
        &mut img,
        vd1 + 8,
        elf_sysv_hash(X86_64_VDSO_VERSION.as_bytes()),
    ); // vd_hash
    put_u32(&mut img, vd1 + 12, 20); // vd_aux
    put_u32(&mut img, vd1 + 16, 0); // vd_next
    put_u32(&mut img, vd1 + 20, STR_OFF_VER); // vda_name
    put_u32(&mut img, vd1 + 24, 0); // vda_next

    // 8. `.dynamic` (0x2F0..0x3A0)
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

    // 9. `.text` (0x400..0x609)
    copy_bytes(&mut img, TEXT_OFF, &X86_64_VDSO_TEXT_BYTES);

    // 10. `.shstrtab` (0x700..0x74C)
    copy_bytes(&mut img, SHSTRTAB_OFF, SHSTRTAB_BYTES);

    // 11. Section headers (0x780..0x9C0)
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
        1, // first non-local symbol index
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
// Linux x86-64 hardware TSC readers and calibration helpers
// ============================================================================

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux_tsc {
    use core::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use rvisor_kernel_core::Host;

    use crate::sys;
    use crate::vdso::compute_mult_shift;

    const PR_GET_TSC: usize = 25;
    const PR_TSC_ENABLE: u32 = 1;

    /// Process-wide cached TSC frequency in Hz (`0` = uncalibrated).
    static CACHED_TSC_FREQ_HZ: AtomicU64 = AtomicU64::new(0);
    static CALIBRATION_LOCK: Mutex<()> = Mutex::new(());

    /// Query `prctl(PR_GET_TSC)` to confirm userspace `RDTSC` is permitted (`CR4.TSD == 0`).
    fn tsc_enabled_in_userspace() -> bool {
        let mut mode: u32 = 0;
        // SAFETY: `PR_GET_TSC` writes a single `u32` (`PR_TSC_ENABLE` or `PR_TSC_SIGSEGV`)
        // into `mode`; remaining arguments are zero per Linux `prctl(2)` ABI.
        let rc = sys::decode_ret(unsafe {
            sys::syscall6(
                sys::SYS_PRCTL,
                PR_GET_TSC,
                core::ptr::from_mut(&mut mode) as usize,
                0,
                0,
                0,
                0,
            )
        });
        matches!(rc, Ok(0)) && mode == PR_TSC_ENABLE
    }

    /// Read the 64-bit x86-64 Time Stamp Counter (`RDTSC`) bracketed by `lfence`
    /// so the counter read cannot be speculatively hoisted or sunk across surrounding
    /// host clock reads or seqlock operations.
    ///
    /// Intentionally omits `nomem` so the compiler treats this `asm!` block as a
    /// memory-ordering barrier. Callers must verify [`has_invariant_tsc`] (which checks
    /// `prctl(PR_GET_TSC) == PR_TSC_ENABLE`) before invoking `read_tsc` on hosts where
    /// userspace `RDTSC` may raise `SIGSEGV`.
    #[inline]
    pub fn read_tsc() -> u64 {
        let lo: u32;
        let hi: u32;
        // SAFETY: `lfence; rdtsc; lfence` reads the hardware TSC into `edx:eax` with
        // full execution serialization; callers guard invocation with `has_invariant_tsc()`.
        unsafe {
            core::arch::asm!(
                "lfence",
                "rdtsc",
                "lfence",
                out("eax") lo,
                out("edx") hi,
                options(nostack, preserves_flags),
            );
        }
        ((hi as u64) << 32) | (lo as u64)
    }

    /// Returns `true` iff the CPU advertises an Invariant TSC (`CPUID 0x8000_0007`
    /// EDX bit 8) **and** Linux allows userspace `RDTSC` (`prctl(PR_GET_TSC) ==
    /// PR_TSC_ENABLE`).
    pub fn has_invariant_tsc() -> bool {
        let max_ext = core::arch::x86_64::__cpuid(0x8000_0000).eax;
        if max_ext < 0x8000_0007 {
            return false;
        }
        let invariant = (core::arch::x86_64::__cpuid(0x8000_0007).edx & (1 << 8)) != 0;
        invariant && tsc_enabled_in_userspace()
    }

    /// Compute the hardware TSC frequency in Hz from raw CPUID leaf `0x15`
    /// `(eax = denominator, ebx = numerator, ecx = crystal_hz)` values.
    ///
    /// Returns `None` if any field is zero, if `ecx * ebx / eax` overflows `u64`
    /// or truncates to `0`, or if `compute_mult_shift(freq)` rejects the result.
    pub(crate) fn tsc_hz_from_cpuid_leaf15(eax: u32, ebx: u32, ecx: u32) -> Option<u64> {
        if eax == 0 || ebx == 0 || ecx == 0 {
            return None;
        }
        let freq_u128 = ((ecx as u128) * (ebx as u128)) / (eax as u128);
        let freq = u64::try_from(freq_u128).ok()?;
        (freq > 0 && compute_mult_shift(freq).is_some()).then_some(freq)
    }

    /// Detect the exact hardware TSC frequency in Hz from CPUID leaf `0x15` (TSC /
    /// Core Crystal Clock Information), returning `None` if invariant userspace TSC
    /// is unavailable or leaf `0x15` does not populate all three `(eax, ebx, ecx)`
    /// fields.
    pub fn detect_tsc_freq_hz() -> Option<u64> {
        if !has_invariant_tsc() {
            return None;
        }
        let max_basic = core::arch::x86_64::__cpuid(0).eax;
        if max_basic < 0x15 {
            return None;
        }
        let leaf15 = core::arch::x86_64::__cpuid(0x15);
        tsc_hz_from_cpuid_leaf15(leaf15.eax, leaf15.ebx, leaf15.ecx)
    }

    /// KVM can supply a virtual TSC rate in kHz even when leaf 0x15 is empty.
    /// Only interpret the timing leaf under its advertised hypervisor signature.
    pub(super) fn kvm_tsc_freq_hz(
        cpuid: impl Fn(u32) -> core::arch::x86_64::CpuidResult,
    ) -> Option<u64> {
        if cpuid(1).ecx & (1 << 31) == 0 {
            return None;
        }
        let hv = cpuid(0x4000_0000);
        if hv.eax < 0x4000_0010
            || hv.ebx.to_le_bytes() != *b"KVMK"
            || hv.ecx.to_le_bytes() != *b"VMKV"
            || hv.edx.to_le_bytes() != *b"M\0\0\0"
        {
            return None;
        }
        let hz = u64::from(cpuid(0x4000_0010).eax) * 1000;
        (hz != 0 && compute_mult_shift(hz).is_some()).then_some(hz)
    }

    /// Sample a tightly bracketed `(tsc_midpoint, host_mono_ns)` pair by taking
    /// up to 8 back-to-back readings and selecting the narrowest `t_b - t_a`
    /// bracket, filtering out timer interrupts and hypervisor preemptions.
    fn sample_tsc_mono_tight(host: &dyn Host) -> Option<(u64, u64)> {
        let mut best: Option<(u64, u64, u64)> = None; // (width_ticks, tsc_mid, mono_ns)
        for _ in 0..8 {
            let t_a = read_tsc();
            let ns = host.monotonic_nanos();
            let t_b = read_tsc();
            if t_b < t_a {
                continue;
            }
            let width = t_b - t_a;
            let mid = t_a + width / 2;
            if best.is_none_or(|(best_w, _, _)| width < best_w) {
                best = Some((width, mid, ns));
            }
        }
        best.map(|(_, mid, ns)| (mid, ns))
    }

    /// Measure one 5 ms `(delta_tsc, delta_ns)` bracket sandwiched around
    /// `host.monotonic_nanos()`, aborting cleanly if `host.monotonic_nanos()` fails
    /// to advance within a 25 ms wall-clock budget.
    fn measure_tsc_bracket_hz(host: &dyn Host) -> Option<u64> {
        const TARGET_WINDOW_NS: u64 = 5_000_000; // 5 ms
        const MAX_WALL_BUDGET: Duration = Duration::from_millis(25);

        let wall_start = Instant::now();
        let (t0, ns0) = sample_tsc_mono_tight(host)?;

        loop {
            for _ in 0..256 {
                core::hint::spin_loop();
            }
            let now_ns = host.monotonic_nanos();
            if now_ns.saturating_sub(ns0) >= TARGET_WINDOW_NS {
                break;
            }
            if wall_start.elapsed() >= MAX_WALL_BUDGET {
                return None;
            }
        }

        let (t1, ns1) = sample_tsc_mono_tight(host)?;
        if t1 <= t0 || ns1 <= ns0 {
            return None;
        }

        let dtsc = (t1 - t0) as u128;
        let dns = (ns1 - ns0) as u128;
        let freq_u128 = (dtsc * 1_000_000_000u128 + (dns / 2)) / dns;
        let freq = u64::try_from(freq_u128).ok()?;
        (freq > 0 && compute_mult_shift(freq).is_some()).then_some(freq)
    }

    /// Pure frequency-resolution cascade shared with [`calibrate_tsc_freq_hz`]
    /// so tests can inject `!invariant_tsc`, non-zero CPUID leaf `0x15`, or
    /// bracket-measurement failures without touching hardware registers.
    pub(crate) fn resolve_tsc_freq_hz<FLeaf15, FBracket>(
        invariant_tsc: bool,
        detect_leaf15: FLeaf15,
        mut measure_bracket: FBracket,
    ) -> Option<u64>
    where
        FLeaf15: FnOnce() -> Option<u64>,
        FBracket: FnMut() -> Option<u64>,
    {
        if !invariant_tsc {
            return None;
        }
        if let Some(freq) = detect_leaf15() {
            return Some(freq);
        }
        let mut samples = [0u64; 3];
        let mut count = 0usize;
        for _ in 0..3 {
            if let Some(freq) = measure_bracket() {
                samples[count] = freq;
                count += 1;
            }
        }
        if count == 0 {
            return None;
        }
        let valid = &mut samples[..count];
        valid.sort_unstable();
        Some(valid[count / 2])
    }

    /// Determine the hardware TSC frequency in Hz for vDSO fixed-point calibration:
    ///
    /// 1. Returns `None` immediately if [`has_invariant_tsc`] is `false`.
    /// 2. Returns the process-wide cached frequency if already determined.
    /// 3. Queries CPUID leaf `0x15`, then the advertised KVM timing leaf.
    /// 4. Falls back to a one-time median-of-3 × 5 ms sandwich calibration against
    ///    `host.monotonic_nanos()`, caching the result process-wide so subsequent
    ///    sandbox installations are instant.
    pub fn calibrate_tsc_freq_hz(host: &dyn Host) -> Option<u64> {
        if !has_invariant_tsc() {
            return None;
        }
        let cached = CACHED_TSC_FREQ_HZ.load(Ordering::Acquire);
        if cached != 0 {
            return Some(cached);
        }

        let _guard = CALIBRATION_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cached = CACHED_TSC_FREQ_HZ.load(Ordering::Acquire);
        if cached != 0 {
            return Some(cached);
        }

        let freq = resolve_tsc_freq_hz(
            true,
            || detect_tsc_freq_hz().or_else(|| kvm_tsc_freq_hz(core::arch::x86_64::__cpuid)),
            || measure_tsc_bracket_hz(host),
        )?;
        CACHED_TSC_FREQ_HZ.store(freq, Ordering::Release);
        Some(freq)
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use linux_tsc::{calibrate_tsc_freq_hz, detect_tsc_freq_hz, has_invariant_tsc, read_tsc};

// ============================================================================
// Platform Installation Helper
// ============================================================================

/// Installed x86-64 vDSO + `vvar` mapping handles and warden-side [`VvarUpdater`].
///
/// Fields are encapsulated so external code cannot silently alias or prematurely
/// release the `vvar` region while `updater` holds a pointer to it. Use
/// [`Self::uninstall`] to unmap from a live address space and release both backing
/// regions, or [`Self::release`] after the guest address space has already been dropped.
pub struct InstalledX86_64Vdso {
    vvar_region: HostRegion,
    vdso_region: HostRegion,
    updater: VvarUpdater,
}

impl InstalledX86_64Vdso {
    /// Backing [`HostRegion`] of the `vvar` data page.
    ///
    /// Callers must NOT pass `vvar_region().id` to `Host::release_region` while this
    /// [`InstalledX86_64Vdso`] is alive; use [`Self::uninstall`] or [`Self::release`].
    #[inline]
    pub const fn vvar_region(&self) -> HostRegion {
        self.vvar_region
    }

    /// Backing [`HostRegion`] of the ELF64 vDSO code page.
    #[inline]
    pub const fn vdso_region(&self) -> HostRegion {
        self.vdso_region
    }

    /// Guest virtual address of the read-only `vvar` page ([`X86_64_VVAR_PAGE`]).
    #[inline]
    pub const fn vvar_guest_addr(&self) -> u64 {
        X86_64_VVAR_PAGE
    }

    /// Guest virtual address of the read+exec vDSO ELF64 image (`AT_SYSINFO_EHDR`,
    /// [`X86_64_VDSO_PAGE`]).
    #[inline]
    pub const fn vdso_guest_addr(&self) -> u64 {
        X86_64_VDSO_PAGE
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
    pub fn uninstall<H: Host + ?Sized, P: Platform + ?Sized>(
        self,
        host: &H,
        platform: &P,
        space: SpaceId,
    ) -> Result<(), VdsoInstallError> {
        let Self {
            vvar_region,
            vdso_region,
            updater: _,
        } = self;
        let u1 = platform.unmap(
            space,
            GuestRange::new(X86_64_VDSO_PAGE, VDSO_PAGE_SIZE as u64),
        );
        let u2 = platform.unmap(
            space,
            GuestRange::new(X86_64_VVAR_PAGE, VDSO_PAGE_SIZE as u64),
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

/// Allocate and map the x86-64 `vvar` (RO at [`X86_64_VVAR_PAGE`]) and `vdso` (RX at
/// [`X86_64_VDSO_PAGE`]) pages into `space` using `host` and `platform`.
///
/// On Linux x86-64 with an invariant userspace TSC ([`has_invariant_tsc`]), performs
/// an initial [`VvarUpdater::calibrate_from_host`] so the guest immediately executes
/// zero-trap `__vdso_clock_gettime` / `__vdso_gettimeofday` / `__vdso_time`. When
/// invariant userspace TSC is unavailable, leaves `vvar` in syscall-fallback mode
/// (`mult = 0`) so guest calls fall back cleanly to raw `syscall` without invoking `rdtsc`.
///
/// # Safety
/// The returned [`InstalledX86_64Vdso`] contains a [`VvarUpdater`] holding a raw pointer
/// into the `vvar` [`HostRegion`] allocated from `host`. Callers must ensure:
/// - `host` outlives the returned [`InstalledX86_64Vdso`], and
/// - `host.release_region(vdso.vvar_region().id)` is NOT called (and the `vvar` region is
///   not mutated via another writer) while [`InstalledX86_64Vdso`] is alive; tear down via
///   [`InstalledX86_64Vdso::uninstall`] or [`InstalledX86_64Vdso::release`].
pub unsafe fn install_x86_64_vdso<H: Host, P: Platform + ?Sized>(
    host: &H,
    platform: &P,
    space: SpaceId,
) -> Result<InstalledX86_64Vdso, VdsoInstallError> {
    let vvar_region = host.alloc_backing(VDSO_PAGE_SIZE)?;
    let vdso_region = match host.alloc_backing(VDSO_PAGE_SIZE) {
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

    let image = build_x86_64_vdso_image();
    // SAFETY: `vdso_region.base` was checked non-null and `vdso_region.len >= VDSO_PAGE_SIZE`,
    // pointing to freshly allocated RW memory owned by `host`.
    unsafe {
        core::ptr::copy_nonoverlapping(image.as_ptr(), vdso_region.base as *mut u8, VDSO_PAGE_SIZE);
    }

    // SAFETY: Caller guarantees `host` outlives `InstalledX86_64Vdso` and `vvar_region` is
    // not released or aliased while `InstalledX86_64Vdso` is alive.
    #[allow(unused_mut)]
    let mut updater = match unsafe { VvarUpdater::from_host_region(&vvar_region) } {
        Ok(u) => u,
        Err(e) => {
            let _ = host.release_region(vvar_region.id);
            let _ = host.release_region(vdso_region.id);
            return Err(e.into());
        }
    };

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if has_invariant_tsc() {
        if let Err(e) = updater.calibrate_from_host(host) {
            let _ = updater;
            let _ = host.release_region(vvar_region.id);
            let _ = host.release_region(vdso_region.id);
            return Err(e.into());
        }
    } else {
        updater.set_fallback_required();
    }

    if let Err(e) = platform.map(
        space,
        GuestRange::new(X86_64_VVAR_PAGE, VDSO_PAGE_SIZE as u64),
        MapSource::Extents(ExtentRun {
            region: vvar_region.id,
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
        GuestRange::new(X86_64_VDSO_PAGE, VDSO_PAGE_SIZE as u64),
        MapSource::Extents(ExtentRun {
            region: vdso_region.id,
            offset: 0,
            len: VDSO_PAGE_SIZE as u64,
        }),
        Prot::READ.union(Prot::EXEC),
    ) {
        let _ = platform.unmap(
            space,
            GuestRange::new(X86_64_VVAR_PAGE, VDSO_PAGE_SIZE as u64),
        );
        let _ = updater;
        let _ = host.release_region(vvar_region.id);
        let _ = host.release_region(vdso_region.id);
        return Err(e.into());
    }

    Ok(InstalledX86_64Vdso {
        vvar_region,
        vdso_region,
        updater,
    })
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use super::linux_tsc::{resolve_tsc_freq_hz, tsc_hz_from_cpuid_leaf15};

    use crate::vdso::{VvarData, VvarError, VvarUpdater, read_vvar_consistent};
    use rvisor_kernel_core::Host;

    #[test]
    fn kvm_tsc_frequency_requires_an_advertised_kvm_timing_leaf() {
        use core::arch::x86_64::CpuidResult;
        let detect = |hypervisor, signature, max_leaf, khz| {
            super::linux_tsc::kvm_tsc_freq_hz(|leaf| {
                let mut value = CpuidResult {
                    eax: 0,
                    ebx: 0,
                    ecx: 0,
                    edx: 0,
                };
                match leaf {
                    1 => value.ecx = if hypervisor { 1 << 31 } else { 0 },
                    0x4000_0000 => {
                        assert!(hypervisor);
                        value.eax = max_leaf;
                        value.ebx = u32::from_le_bytes(signature);
                        value.ecx = u32::from_le_bytes(*b"VMKV");
                        value.edx = u32::from_le_bytes(*b"M\0\0\0");
                    }
                    0x4000_0010 => {
                        assert!(max_leaf >= leaf && signature == *b"KVMK");
                        value.eax = khz;
                    }
                    _ => panic!("unexpected CPUID leaf {leaf:x}"),
                }
                value
            })
        };
        assert_eq!(
            detect(true, *b"KVMK", 0x4000_0010, 2_700_000),
            Some(2_700_000_000)
        );
        assert_eq!(detect(true, *b"KVMK", 0x4000_0010, 0), None);
        assert_eq!(detect(true, *b"KVMK", 0x4000_0001, 2_700_000), None);
        assert_eq!(detect(true, *b"XenV", 0x4000_0010, 2_700_000), None);
        assert_eq!(detect(false, *b"KVMK", 0x4000_0010, 2_700_000), None);
    }

    #[test]
    fn cpuid_leaf15_crystal_clock_hz_exact_and_edge_cases() {
        // Real Intel CPUID leaf 0x15 crystal-clock ratios (non-zero ecx):
        // Skylake / Ice Lake / Sapphire Rapids / Alder Lake examples
        assert_eq!(
            tsc_hz_from_cpuid_leaf15(2, 216, 24_000_000),
            Some(2_592_000_000)
        );
        assert_eq!(
            tsc_hz_from_cpuid_leaf15(2, 250, 24_000_000),
            Some(3_000_000_000)
        );
        assert_eq!(
            tsc_hz_from_cpuid_leaf15(2, 208, 25_000_000),
            Some(2_600_000_000)
        );
        assert_eq!(
            tsc_hz_from_cpuid_leaf15(1, 128, 38_400_000),
            Some(4_915_200_000)
        );
        assert_eq!(
            tsc_hz_from_cpuid_leaf15(7, 840, 25_000_000),
            Some(3_000_000_000)
        );

        // Zero denominator, numerator, or crystal clock -> None (forces bracket calibration).
        assert_eq!(tsc_hz_from_cpuid_leaf15(0, 216, 24_000_000), None);
        assert_eq!(tsc_hz_from_cpuid_leaf15(2, 0, 24_000_000), None);
        assert_eq!(tsc_hz_from_cpuid_leaf15(2, 216, 0), None);

        // Integer truncation to 0 -> None.
        assert_eq!(tsc_hz_from_cpuid_leaf15(2, 1, 1), None);

        // Maximum u32 * u32 product (`(2^32 - 1)^2 < u64::MAX`) computes cleanly via u128
        // without intermediate 32-bit overflow!
        assert_eq!(
            tsc_hz_from_cpuid_leaf15(1, u32::MAX, u32::MAX),
            Some((u32::MAX as u64) * (u32::MAX as u64))
        );
    }

    #[test]
    fn resolve_tsc_freq_hz_injection_covers_leaf15_non_invariant_and_brackets() {
        // 1. !invariant_tsc short-circuits immediately without probing leaf 0x15 or brackets.
        assert_eq!(
            resolve_tsc_freq_hz(
                false,
                || panic!("must not query leaf 0x15 when !invariant_tsc"),
                || panic!("must not measure brackets when !invariant_tsc"),
            ),
            None
        );

        // 2. Non-zero CPUID leaf 0x15 returns exact crystal frequency without bracket sleep.
        let freq = resolve_tsc_freq_hz(
            true,
            || tsc_hz_from_cpuid_leaf15(2, 216, 24_000_000),
            || panic!("must not fall back to bracket calibration when leaf 0x15 succeeds"),
        );
        assert_eq!(freq, Some(2_592_000_000));

        // 3. Leaf 0x15 unavailable -> median of 3 bracket samples.
        let mut iter = [
            Some(4_310_000_000),
            Some(4_290_000_000),
            Some(4_300_000_000),
        ]
        .into_iter();
        let freq = resolve_tsc_freq_hz(true, || None, || iter.next().flatten());
        assert_eq!(freq, Some(4_300_000_000));

        // 4. Partial bracket failures (only 1 valid sample) still succeeds cleanly.
        let mut iter = [None, Some(3_500_000_000), None].into_iter();
        let freq = resolve_tsc_freq_hz(true, || None, || iter.next().flatten());
        assert_eq!(freq, Some(3_500_000_000));

        // 5. All brackets fail -> None.
        let freq = resolve_tsc_freq_hz(true, || None, || None);
        assert_eq!(freq, None);
    }

    #[test]
    fn vvar_x86_64_non_invariant_tsc_fallback_preserves_cntvct_and_skips_rdtsc() {
        let host = crate::LinuxHost::new();
        let region = host.alloc_backing(4096).expect("alloc_backing");
        let base = region.base as *mut u8;
        {
            // SAFETY: `region` is a freshly mapped 4 KiB page-aligned RW backing.
            let mut updater =
                unsafe { VvarUpdater::from_raw(base) }.expect("VvarUpdater::from_raw");

            // Calibrate first so `cntvct_base` and `mono_base_ns` hold real non-zero values.
            let cal = updater
                .calibrate(
                    1_000_000_000,
                    1_700_000_000_000_000_000,
                    0x1234_5678_9abc,
                    3_000_000_000,
                )
                .expect("initial calibrate");
            assert_ne!(cal.mult, 0);
            assert_ne!(cal.shift, 0);
            assert_eq!(cal.cntvct_base, 0x1234_5678_9abc);

            // 1. Injected `!has_invariant_tsc()` on `freeze_for_snapshot_with_tsc`:
            //    MUST NOT invoke `rdtsc`, MUST clear `(mult, shift) = (0, 0)` (syscall fallback),
            //    and MUST NOT clobber `cntvct_base` with `0`!
            let frozen = updater.freeze_for_snapshot_with_tsc(false, || {
                panic!("freeze_for_snapshot_with_tsc must not read RDTSC when !invariant_tsc")
            });
            assert_eq!(frozen.mult, 0);
            assert_eq!(frozen.shift, 0);
            assert_eq!(frozen.cntvct_base, 0x1234_5678_9abc);
            assert_eq!(frozen.seq, cal.seq + 2);
            // SAFETY: `base` points to the live initialized `vvar` page.
            let observed = unsafe { read_vvar_consistent(base.cast::<VvarData>()) };
            assert_eq!(observed, frozen);

            // 2. Re-calibrate, then inject calibration failure (`calibrate_fn -> None`) in
            //    `calibrate_from_host_with_tsc`: MUST switch to fallback `(0, 0)`, skip `RDTSC`,
            //    preserve `cntvct_base`, and return `Err(VvarError::InvalidFrequency)`.
            let cal2 = updater
                .calibrate(
                    2_000_000_000,
                    1_700_000_001_000_000_000,
                    0xdead_beef_0000,
                    3_000_000_000,
                )
                .expect("re-calibrate");
            assert_ne!(cal2.mult, 0);
            let err = updater.calibrate_from_host_with_tsc(
                &host,
                |_| None,
                || {
                    panic!(
                        "calibrate_from_host_with_tsc must not read RDTSC when calibration returns None"
                    )
                },
            );
            assert_eq!(err, Err(VvarError::InvalidFrequency));
            // SAFETY: `base` points to the live initialized `vvar` page.
            let after = unsafe { read_vvar_consistent(base.cast::<VvarData>()) };
            assert_eq!(after.mult, 0);
            assert_eq!(after.shift, 0);
            assert_eq!(after.cntvct_base, 0xdead_beef_0000);
            assert_eq!(after.seq, cal2.seq + 2);

            // 3. Injected leaf `0x15` frequency + deterministic mock `RDTSC` happy path on
            //    `calibrate_from_host_with_tsc`: verifies midpoint `cntvct_base`, exact
            //    `cntfrq_hz`, and non-zero `(mult, shift)` published to the `vvar` page.
            let leaf15_hz = tsc_hz_from_cpuid_leaf15(2, 200, 24_000_000).expect("2.4 GHz");
            let mut mock_tsc = [10_000_000u64, 10_000_200u64].into_iter();
            let cal3 = updater
                .calibrate_from_host_with_tsc(
                    &host,
                    |_| Some(leaf15_hz),
                    || mock_tsc.next().expect("two bracketed RDTSC reads"),
                )
                .expect("happy-path injected leaf15 calibration");
            assert_eq!(cal3.cntfrq_hz, 2_400_000_000);
            assert_eq!(cal3.cntvct_base, 10_000_100);
            assert_ne!(cal3.mult, 0);
            assert_ne!(cal3.shift, 0);
            assert_eq!(cal3.seq, after.seq + 2);
            // SAFETY: `base` points to the live initialized `vvar` page.
            let observed3 = unsafe { read_vvar_consistent(base.cast::<VvarData>()) };
            assert_eq!(observed3, cal3);
        }
        host.release_region(region.id).expect("release_region");
    }
}
