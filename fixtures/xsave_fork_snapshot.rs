//! x86-64 fixture: verifies that live x87/SSE/AVX/AVX-512 register state
//! (`ymm0..ymm15` upper halves, and `zmm0..zmm31` + `k0..k7` when AVX-512F+BW
//! is available, plus `MXCSR`) survives `fork(2)` and live snapshot/restore
//! (issue #1382).
//!
//! Built on demand (musl-static, x86-64 only) by `crates/rvisor-warden/tests/xsave_signals.rs`.
//!
//! Usage:
//! - `xsave-fork-snapshot fork`
//! - `xsave-fork-snapshot snapshot`

#![no_main]
#![allow(clippy::all)]

use core::arch::global_asm;
use core::arch::x86_64::__cpuid_count;
use std::ffi::{c_char, c_int, c_void};

const SYS_WAIT4: i64 = 61;
const SYS_EXIT_GROUP: i64 = 231;

/// Vector registers: `z` holds `xmm`/`ymm`/`zmm` `i` at `i * stride`, then `k0..k7`, `MXCSR`.
#[repr(C, align(64))]
#[derive(Clone, Copy)]
struct V {
    z: [u8; 2048],
    k: [u64; 8],
    mxcsr: u32,
    _pad: [u8; 60],
}

const V0: V = V {
    z: [0; 2048],
    k: [0; 8],
    mxcsr: 0,
    _pad: [0; 60],
};

#[derive(Clone, Copy, PartialEq)]
enum Vx {
    Sse,
    Avx,
    Avx512,
}

impl Vx {
    fn regs(self) -> (usize, usize) {
        match self {
            Vx::Sse => (16, 16),
            Vx::Avx => (16, 32),
            Vx::Avx512 => (32, 64),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Vx::Sse => "sse",
            Vx::Avx => "avx",
            Vx::Avx512 => "avx512",
        }
    }
}

#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

unsafe extern "C" {
    fn syscall(n: i64, ...) -> i64;
    fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;

    fn vx_fork_sse(want: *const V, out: *mut V) -> i64;
    fn vx_fork_avx(want: *const V, out: *mut V) -> i64;
    fn vx_fork_avx512(want: *const V, out: *mut V) -> i64;

    fn vx_snap_sse(
        want: *const V,
        out: *mut V,
        ready: *const u8,
        ready_len: usize,
        ts: *const Timespec,
    );
    fn vx_snap_avx(
        want: *const V,
        out: *mut V,
        ready: *const u8,
        ready_len: usize,
        ts: *const Timespec,
    );
    fn vx_snap_avx512(
        want: *const V,
        out: *mut V,
        ready: *const u8,
        ready_len: usize,
        ts: *const Timespec,
    );
}

fn say(s: &str) {
    unsafe { write(1, s.as_ptr().cast(), s.len()) };
}

fn exit_group(code: i32) -> ! {
    unsafe { syscall(SYS_EXIT_GROUP, code as i64) };
    loop {}
}

fn xgetbv0() -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { core::arch::asm!("xgetbv", in("ecx") 0, out("eax") lo, out("edx") hi) };
    u64::from(hi) << 32 | u64::from(lo)
}

fn detect_vx() -> (Vx, u64) {
    let l1 = __cpuid_count(1, 0);
    let l7 = __cpuid_count(7, 0);
    if l1.ecx & (1 << 27) == 0 {
        return (Vx::Sse, 3);
    }
    let xcr0 = xgetbv0();
    let avx2 = l1.ecx & (1 << 28) != 0 && l7.ebx & (1 << 5) != 0 && xcr0 & 0x6 == 0x6;
    let avx512 = avx2 && l7.ebx & (1 << 16) != 0 && l7.ebx & (1 << 30) != 0 && xcr0 & 0xe6 == 0xe6;
    let vx = if avx512 {
        Vx::Avx512
    } else if avx2 {
        Vx::Avx
    } else {
        Vx::Sse
    };
    (vx, xcr0 & !(1 << 18))
}

fn pattern(seed: u64) -> V {
    let mut v = V0;
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for c in v.z.chunks_mut(8) {
        c.copy_from_slice(&next().to_le_bytes());
    }
    for k in &mut v.k {
        *k = next();
    }
    v.mxcsr = 0x1f80 | 0x2000;
    v
}

fn check_same(vx: Vx, want: &V, got: &V) -> Result<(), String> {
    let (n, stride) = vx.regs();
    for i in 0..n {
        let r = i * stride..(i + 1) * stride;
        if want.z[r.clone()] != got.z[r.clone()] {
            return Err(format!(
                "vector reg {i} mismatch: got {:02x?}, want {:02x?}",
                &got.z[r.clone()],
                &want.z[r]
            ));
        }
    }
    if vx == Vx::Avx512 {
        for i in 0..8 {
            if want.k[i] != got.k[i] {
                return Err(format!(
                    "k{i} mismatch: got {:#x}, want {:#x}",
                    got.k[i], want.k[i]
                ));
            }
        }
    }
    if want.mxcsr != got.mxcsr {
        return Err(format!(
            "mxcsr mismatch: got {:#x}, want {:#x}",
            got.mxcsr, want.mxcsr
        ));
    }
    Ok(())
}

fn run_fork(vx: Vx) -> ! {
    let want = pattern(0x1382_f04c);
    let mut got = V0;
    let pid = unsafe {
        match vx {
            Vx::Sse => vx_fork_sse(&want, &mut got),
            Vx::Avx => vx_fork_avx(&want, &mut got),
            Vx::Avx512 => vx_fork_avx512(&want, &mut got),
        }
    };
    if pid < 0 {
        say(&format!("FAIL fork returned {pid}\n"));
        exit_group(1);
    }
    if pid == 0 {
        if let Err(e) = check_same(vx, &want, &got) {
            say(&format!("FAIL child {e}\n"));
            exit_group(2);
        }
        say("xsave-fork: child PASS\n");
        exit_group(0);
    }
    if let Err(e) = check_same(vx, &want, &got) {
        say(&format!("FAIL parent {e}\n"));
        exit_group(3);
    }
    let mut status: i32 = 0;
    let w = unsafe { syscall(SYS_WAIT4, pid, &mut status as *mut i32, 0i64, 0usize) };
    if w != pid {
        say(&format!("FAIL wait4 returned {w}, expected {pid}\n"));
        exit_group(4);
    }
    if status != 0 {
        say(&format!("FAIL child exited with wstatus {status:#x}\n"));
        exit_group(5);
    }
    say("xsave-fork: PASS\n");
    exit_group(0);
}

fn run_snapshot(vx: Vx) -> ! {
    let want = pattern(0x1382_5aa9);
    let mut got = V0;
    let ready = b"READY\n";
    let ts = Timespec {
        tv_sec: 0,
        tv_nsec: 500_000_000,
    };
    unsafe {
        match vx {
            Vx::Sse => vx_snap_sse(&want, &mut got, ready.as_ptr(), ready.len(), &ts),
            Vx::Avx => vx_snap_avx(&want, &mut got, ready.as_ptr(), ready.len(), &ts),
            Vx::Avx512 => vx_snap_avx512(&want, &mut got, ready.as_ptr(), ready.len(), &ts),
        }
    }
    if let Err(e) = check_same(vx, &want, &got) {
        say(&format!("FAIL snapshot {e}\n"));
        exit_group(2);
    }
    say("xsave-snapshot: PASS\n");
    exit_group(0);
}

#[unsafe(no_mangle)]
pub extern "C" fn main(argc: c_int, argv: *const *const c_char) -> c_int {
    let (vx, xfeatures) = detect_vx();
    say(&format!("vector: {} xfeatures={xfeatures:#x}\n", vx.name()));
    let mode = if argc >= 2 {
        let ptr = unsafe { *argv.add(1) };
        let cstr = unsafe { std::ffi::CStr::from_ptr(ptr) };
        cstr.to_str().unwrap_or("")
    } else {
        "fork"
    };
    match mode {
        "fork" => run_fork(vx),
        "snapshot" => run_snapshot(vx),
        other => {
            say(&format!("FAIL unknown mode {other}\n"));
            exit_group(1);
        }
    }
}

global_asm!(
    // ------------------------------------------------------------------------
    // SSE: vx_fork_sse(rdi = want, rsi = out) -> rax = fork_pid
    // ------------------------------------------------------------------------
    ".globl vx_fork_sse", ".type vx_fork_sse, @function", "vx_fork_sse:",
    "mov r9, rsi",
    "movdqa xmm0,  [rdi + 0]",
    "movdqa xmm1,  [rdi + 16]",
    "movdqa xmm2,  [rdi + 32]",
    "movdqa xmm3,  [rdi + 48]",
    "movdqa xmm4,  [rdi + 64]",
    "movdqa xmm5,  [rdi + 80]",
    "movdqa xmm6,  [rdi + 96]",
    "movdqa xmm7,  [rdi + 112]",
    "movdqa xmm8,  [rdi + 128]",
    "movdqa xmm9,  [rdi + 144]",
    "movdqa xmm10, [rdi + 160]",
    "movdqa xmm11, [rdi + 176]",
    "movdqa xmm12, [rdi + 192]",
    "movdqa xmm13, [rdi + 208]",
    "movdqa xmm14, [rdi + 224]",
    "movdqa xmm15, [rdi + 240]",
    "ldmxcsr [rdi + 2112]",
    "mov eax, 57",
    "syscall",
    "movdqa [r9 + 0],   xmm0",
    "movdqa [r9 + 16],  xmm1",
    "movdqa [r9 + 32],  xmm2",
    "movdqa [r9 + 48],  xmm3",
    "movdqa [r9 + 64],  xmm4",
    "movdqa [r9 + 80],  xmm5",
    "movdqa [r9 + 96],  xmm6",
    "movdqa [r9 + 112], xmm7",
    "movdqa [r9 + 128], xmm8",
    "movdqa [r9 + 144], xmm9",
    "movdqa [r9 + 160], xmm10",
    "movdqa [r9 + 176], xmm11",
    "movdqa [r9 + 192], xmm12",
    "movdqa [r9 + 208], xmm13",
    "movdqa [r9 + 224], xmm14",
    "movdqa [r9 + 240], xmm15",
    "stmxcsr [r9 + 2112]",
    "push 0x1f80",
    "ldmxcsr [rsp]",
    "add rsp, 8",
    "ret",

    // ------------------------------------------------------------------------
    // AVX: vx_fork_avx(rdi = want, rsi = out) -> rax = fork_pid
    // ------------------------------------------------------------------------
    ".globl vx_fork_avx", ".type vx_fork_avx, @function", "vx_fork_avx:",
    "mov r9, rsi",
    "vmovdqa ymm0,  [rdi + 0]",
    "vmovdqa ymm1,  [rdi + 32]",
    "vmovdqa ymm2,  [rdi + 64]",
    "vmovdqa ymm3,  [rdi + 96]",
    "vmovdqa ymm4,  [rdi + 128]",
    "vmovdqa ymm5,  [rdi + 160]",
    "vmovdqa ymm6,  [rdi + 192]",
    "vmovdqa ymm7,  [rdi + 224]",
    "vmovdqa ymm8,  [rdi + 256]",
    "vmovdqa ymm9,  [rdi + 288]",
    "vmovdqa ymm10, [rdi + 320]",
    "vmovdqa ymm11, [rdi + 352]",
    "vmovdqa ymm12, [rdi + 384]",
    "vmovdqa ymm13, [rdi + 416]",
    "vmovdqa ymm14, [rdi + 448]",
    "vmovdqa ymm15, [rdi + 480]",
    "vldmxcsr [rdi + 2112]",
    "mov eax, 57",
    "syscall",
    "vmovdqa [r9 + 0],   ymm0",
    "vmovdqa [r9 + 32],  ymm1",
    "vmovdqa [r9 + 64],  ymm2",
    "vmovdqa [r9 + 96],  ymm3",
    "vmovdqa [r9 + 128], ymm4",
    "vmovdqa [r9 + 160], ymm5",
    "vmovdqa [r9 + 192], ymm6",
    "vmovdqa [r9 + 224], ymm7",
    "vmovdqa [r9 + 256], ymm8",
    "vmovdqa [r9 + 288], ymm9",
    "vmovdqa [r9 + 320], ymm10",
    "vmovdqa [r9 + 352], ymm11",
    "vmovdqa [r9 + 384], ymm12",
    "vmovdqa [r9 + 416], ymm13",
    "vmovdqa [r9 + 448], ymm14",
    "vmovdqa [r9 + 480], ymm15",
    "vstmxcsr [r9 + 2112]",
    "push 0x1f80",
    "vldmxcsr [rsp]",
    "add rsp, 8",
    "vzeroupper",
    "ret",

    // ------------------------------------------------------------------------
    // AVX-512: vx_fork_avx512(rdi = want, rsi = out) -> rax = fork_pid
    // ------------------------------------------------------------------------
    ".globl vx_fork_avx512", ".type vx_fork_avx512, @function", "vx_fork_avx512:",
    "mov r9, rsi",
    "vmovdqa64 zmm0,  [rdi + 0]",
    "vmovdqa64 zmm1,  [rdi + 64]",
    "vmovdqa64 zmm2,  [rdi + 128]",
    "vmovdqa64 zmm3,  [rdi + 192]",
    "vmovdqa64 zmm4,  [rdi + 256]",
    "vmovdqa64 zmm5,  [rdi + 320]",
    "vmovdqa64 zmm6,  [rdi + 384]",
    "vmovdqa64 zmm7,  [rdi + 448]",
    "vmovdqa64 zmm8,  [rdi + 512]",
    "vmovdqa64 zmm9,  [rdi + 576]",
    "vmovdqa64 zmm10, [rdi + 640]",
    "vmovdqa64 zmm11, [rdi + 704]",
    "vmovdqa64 zmm12, [rdi + 768]",
    "vmovdqa64 zmm13, [rdi + 832]",
    "vmovdqa64 zmm14, [rdi + 896]",
    "vmovdqa64 zmm15, [rdi + 960]",
    "vmovdqa64 zmm16, [rdi + 1024]",
    "vmovdqa64 zmm17, [rdi + 1088]",
    "vmovdqa64 zmm18, [rdi + 1152]",
    "vmovdqa64 zmm19, [rdi + 1216]",
    "vmovdqa64 zmm20, [rdi + 1280]",
    "vmovdqa64 zmm21, [rdi + 1344]",
    "vmovdqa64 zmm22, [rdi + 1408]",
    "vmovdqa64 zmm23, [rdi + 1472]",
    "vmovdqa64 zmm24, [rdi + 1536]",
    "vmovdqa64 zmm25, [rdi + 1600]",
    "vmovdqa64 zmm26, [rdi + 1664]",
    "vmovdqa64 zmm27, [rdi + 1728]",
    "vmovdqa64 zmm28, [rdi + 1792]",
    "vmovdqa64 zmm29, [rdi + 1856]",
    "vmovdqa64 zmm30, [rdi + 1920]",
    "vmovdqa64 zmm31, [rdi + 1984]",
    "kmovq k0, [rdi + 2048]",
    "kmovq k1, [rdi + 2056]",
    "kmovq k2, [rdi + 2064]",
    "kmovq k3, [rdi + 2072]",
    "kmovq k4, [rdi + 2080]",
    "kmovq k5, [rdi + 2088]",
    "kmovq k6, [rdi + 2096]",
    "kmovq k7, [rdi + 2104]",
    "vldmxcsr [rdi + 2112]",
    "mov eax, 57",
    "syscall",
    "vmovdqa64 [r9 + 0],    zmm0",
    "vmovdqa64 [r9 + 64],   zmm1",
    "vmovdqa64 [r9 + 128],  zmm2",
    "vmovdqa64 [r9 + 192],  zmm3",
    "vmovdqa64 [r9 + 256],  zmm4",
    "vmovdqa64 [r9 + 320],  zmm5",
    "vmovdqa64 [r9 + 384],  zmm6",
    "vmovdqa64 [r9 + 448],  zmm7",
    "vmovdqa64 [r9 + 512],  zmm8",
    "vmovdqa64 [r9 + 576],  zmm9",
    "vmovdqa64 [r9 + 640],  zmm10",
    "vmovdqa64 [r9 + 704],  zmm11",
    "vmovdqa64 [r9 + 768],  zmm12",
    "vmovdqa64 [r9 + 832],  zmm13",
    "vmovdqa64 [r9 + 896],  zmm14",
    "vmovdqa64 [r9 + 960],  zmm15",
    "vmovdqa64 [r9 + 1024], zmm16",
    "vmovdqa64 [r9 + 1088], zmm17",
    "vmovdqa64 [r9 + 1152], zmm18",
    "vmovdqa64 [r9 + 1216], zmm19",
    "vmovdqa64 [r9 + 1280], zmm20",
    "vmovdqa64 [r9 + 1344], zmm21",
    "vmovdqa64 [r9 + 1408], zmm22",
    "vmovdqa64 [r9 + 1472], zmm23",
    "vmovdqa64 [r9 + 1536], zmm24",
    "vmovdqa64 [r9 + 1600], zmm25",
    "vmovdqa64 [r9 + 1664], zmm26",
    "vmovdqa64 [r9 + 1728], zmm27",
    "vmovdqa64 [r9 + 1792], zmm28",
    "vmovdqa64 [r9 + 1856], zmm29",
    "vmovdqa64 [r9 + 1920], zmm30",
    "vmovdqa64 [r9 + 1984], zmm31",
    "kmovq [r9 + 2048], k0",
    "kmovq [r9 + 2056], k1",
    "kmovq [r9 + 2064], k2",
    "kmovq [r9 + 2072], k3",
    "kmovq [r9 + 2080], k4",
    "kmovq [r9 + 2088], k5",
    "kmovq [r9 + 2096], k6",
    "kmovq [r9 + 2104], k7",
    "vstmxcsr [r9 + 2112]",
    "push 0x1f80",
    "vldmxcsr [rsp]",
    "add rsp, 8",
    "vzeroupper",
    "ret",

    // ------------------------------------------------------------------------
    // SSE: vx_snap_sse(rdi=want, rsi=out, rdx=ready, rcx=ready_len, r8=ts)
    // ------------------------------------------------------------------------
    ".globl vx_snap_sse", ".type vx_snap_sse, @function", "vx_snap_sse:",
    "push r12",
    "push r13",
    "mov r9, rsi",
    "mov r10, rdx",
    "mov r12, rcx",
    "mov r13, r8",
    "movdqa xmm0,  [rdi + 0]",
    "movdqa xmm1,  [rdi + 16]",
    "movdqa xmm2,  [rdi + 32]",
    "movdqa xmm3,  [rdi + 48]",
    "movdqa xmm4,  [rdi + 64]",
    "movdqa xmm5,  [rdi + 80]",
    "movdqa xmm6,  [rdi + 96]",
    "movdqa xmm7,  [rdi + 112]",
    "movdqa xmm8,  [rdi + 128]",
    "movdqa xmm9,  [rdi + 144]",
    "movdqa xmm10, [rdi + 160]",
    "movdqa xmm11, [rdi + 176]",
    "movdqa xmm12, [rdi + 192]",
    "movdqa xmm13, [rdi + 208]",
    "movdqa xmm14, [rdi + 224]",
    "movdqa xmm15, [rdi + 240]",
    "ldmxcsr [rdi + 2112]",
    "mov edi, 1",
    "mov rsi, r10",
    "mov rdx, r12",
    "mov eax, 1",
    "syscall",
    "mov rdi, r13",
    "xor esi, esi",
    "mov eax, 35",
    "syscall",
    "movdqa [r9 + 0],   xmm0",
    "movdqa [r9 + 16],  xmm1",
    "movdqa [r9 + 32],  xmm2",
    "movdqa [r9 + 48],  xmm3",
    "movdqa [r9 + 64],  xmm4",
    "movdqa [r9 + 80],  xmm5",
    "movdqa [r9 + 96],  xmm6",
    "movdqa [r9 + 112], xmm7",
    "movdqa [r9 + 128], xmm8",
    "movdqa [r9 + 144], xmm9",
    "movdqa [r9 + 160], xmm10",
    "movdqa [r9 + 176], xmm11",
    "movdqa [r9 + 192], xmm12",
    "movdqa [r9 + 208], xmm13",
    "movdqa [r9 + 224], xmm14",
    "movdqa [r9 + 240], xmm15",
    "stmxcsr [r9 + 2112]",
    "push 0x1f80",
    "ldmxcsr [rsp]",
    "add rsp, 8",
    "pop r13",
    "pop r12",
    "ret",

    // ------------------------------------------------------------------------
    // AVX: vx_snap_avx(rdi=want, rsi=out, rdx=ready, rcx=ready_len, r8=ts)
    // ------------------------------------------------------------------------
    ".globl vx_snap_avx", ".type vx_snap_avx, @function", "vx_snap_avx:",
    "push r12",
    "push r13",
    "mov r9, rsi",
    "mov r10, rdx",
    "mov r12, rcx",
    "mov r13, r8",
    "vmovdqa ymm0,  [rdi + 0]",
    "vmovdqa ymm1,  [rdi + 32]",
    "vmovdqa ymm2,  [rdi + 64]",
    "vmovdqa ymm3,  [rdi + 96]",
    "vmovdqa ymm4,  [rdi + 128]",
    "vmovdqa ymm5,  [rdi + 160]",
    "vmovdqa ymm6,  [rdi + 192]",
    "vmovdqa ymm7,  [rdi + 224]",
    "vmovdqa ymm8,  [rdi + 256]",
    "vmovdqa ymm9,  [rdi + 288]",
    "vmovdqa ymm10, [rdi + 320]",
    "vmovdqa ymm11, [rdi + 352]",
    "vmovdqa ymm12, [rdi + 384]",
    "vmovdqa ymm13, [rdi + 416]",
    "vmovdqa ymm14, [rdi + 448]",
    "vmovdqa ymm15, [rdi + 480]",
    "vldmxcsr [rdi + 2112]",
    "mov edi, 1",
    "mov rsi, r10",
    "mov rdx, r12",
    "mov eax, 1",
    "syscall",
    "mov rdi, r13",
    "xor esi, esi",
    "mov eax, 35",
    "syscall",
    "vmovdqa [r9 + 0],   ymm0",
    "vmovdqa [r9 + 32],  ymm1",
    "vmovdqa [r9 + 64],  ymm2",
    "vmovdqa [r9 + 96],  ymm3",
    "vmovdqa [r9 + 128], ymm4",
    "vmovdqa [r9 + 160], ymm5",
    "vmovdqa [r9 + 192], ymm6",
    "vmovdqa [r9 + 224], ymm7",
    "vmovdqa [r9 + 256], ymm8",
    "vmovdqa [r9 + 288], ymm9",
    "vmovdqa [r9 + 320], ymm10",
    "vmovdqa [r9 + 352], ymm11",
    "vmovdqa [r9 + 384], ymm12",
    "vmovdqa [r9 + 416], ymm13",
    "vmovdqa [r9 + 448], ymm14",
    "vmovdqa [r9 + 480], ymm15",
    "vstmxcsr [r9 + 2112]",
    "push 0x1f80",
    "vldmxcsr [rsp]",
    "add rsp, 8",
    "vzeroupper",
    "pop r13",
    "pop r12",
    "ret",

    // ------------------------------------------------------------------------
    // AVX-512: vx_snap_avx512(rdi=want, rsi=out, rdx=ready, rcx=ready_len, r8=ts)
    // ------------------------------------------------------------------------
    ".globl vx_snap_avx512", ".type vx_snap_avx512, @function", "vx_snap_avx512:",
    "push r12",
    "push r13",
    "mov r9, rsi",
    "mov r10, rdx",
    "mov r12, rcx",
    "mov r13, r8",
    "vmovdqa64 zmm0,  [rdi + 0]",
    "vmovdqa64 zmm1,  [rdi + 64]",
    "vmovdqa64 zmm2,  [rdi + 128]",
    "vmovdqa64 zmm3,  [rdi + 192]",
    "vmovdqa64 zmm4,  [rdi + 256]",
    "vmovdqa64 zmm5,  [rdi + 320]",
    "vmovdqa64 zmm6,  [rdi + 384]",
    "vmovdqa64 zmm7,  [rdi + 448]",
    "vmovdqa64 zmm8,  [rdi + 512]",
    "vmovdqa64 zmm9,  [rdi + 576]",
    "vmovdqa64 zmm10, [rdi + 640]",
    "vmovdqa64 zmm11, [rdi + 704]",
    "vmovdqa64 zmm12, [rdi + 768]",
    "vmovdqa64 zmm13, [rdi + 832]",
    "vmovdqa64 zmm14, [rdi + 896]",
    "vmovdqa64 zmm15, [rdi + 960]",
    "vmovdqa64 zmm16, [rdi + 1024]",
    "vmovdqa64 zmm17, [rdi + 1088]",
    "vmovdqa64 zmm18, [rdi + 1152]",
    "vmovdqa64 zmm19, [rdi + 1216]",
    "vmovdqa64 zmm20, [rdi + 1280]",
    "vmovdqa64 zmm21, [rdi + 1344]",
    "vmovdqa64 zmm22, [rdi + 1408]",
    "vmovdqa64 zmm23, [rdi + 1472]",
    "vmovdqa64 zmm24, [rdi + 1536]",
    "vmovdqa64 zmm25, [rdi + 1600]",
    "vmovdqa64 zmm26, [rdi + 1664]",
    "vmovdqa64 zmm27, [rdi + 1728]",
    "vmovdqa64 zmm28, [rdi + 1792]",
    "vmovdqa64 zmm29, [rdi + 1856]",
    "vmovdqa64 zmm30, [rdi + 1920]",
    "vmovdqa64 zmm31, [rdi + 1984]",
    "kmovq k0, [rdi + 2048]",
    "kmovq k1, [rdi + 2056]",
    "kmovq k2, [rdi + 2064]",
    "kmovq k3, [rdi + 2072]",
    "kmovq k4, [rdi + 2080]",
    "kmovq k5, [rdi + 2088]",
    "kmovq k6, [rdi + 2096]",
    "kmovq k7, [rdi + 2104]",
    "vldmxcsr [rdi + 2112]",
    "mov edi, 1",
    "mov rsi, r10",
    "mov rdx, r12",
    "mov eax, 1",
    "syscall",
    "mov rdi, r13",
    "xor esi, esi",
    "mov eax, 35",
    "syscall",
    "vmovdqa64 [r9 + 0],    zmm0",
    "vmovdqa64 [r9 + 64],   zmm1",
    "vmovdqa64 [r9 + 128],  zmm2",
    "vmovdqa64 [r9 + 192],  zmm3",
    "vmovdqa64 [r9 + 256],  zmm4",
    "vmovdqa64 [r9 + 320],  zmm5",
    "vmovdqa64 [r9 + 384],  zmm6",
    "vmovdqa64 [r9 + 448],  zmm7",
    "vmovdqa64 [r9 + 512],  zmm8",
    "vmovdqa64 [r9 + 576],  zmm9",
    "vmovdqa64 [r9 + 640],  zmm10",
    "vmovdqa64 [r9 + 704],  zmm11",
    "vmovdqa64 [r9 + 768],  zmm12",
    "vmovdqa64 [r9 + 832],  zmm13",
    "vmovdqa64 [r9 + 896],  zmm14",
    "vmovdqa64 [r9 + 960],  zmm15",
    "vmovdqa64 [r9 + 1024], zmm16",
    "vmovdqa64 [r9 + 1088], zmm17",
    "vmovdqa64 [r9 + 1152], zmm18",
    "vmovdqa64 [r9 + 1216], zmm19",
    "vmovdqa64 [r9 + 1280], zmm20",
    "vmovdqa64 [r9 + 1344], zmm21",
    "vmovdqa64 [r9 + 1408], zmm22",
    "vmovdqa64 [r9 + 1472], zmm23",
    "vmovdqa64 [r9 + 1536], zmm24",
    "vmovdqa64 [r9 + 1600], zmm25",
    "vmovdqa64 [r9 + 1664], zmm26",
    "vmovdqa64 [r9 + 1728], zmm27",
    "vmovdqa64 [r9 + 1792], zmm28",
    "vmovdqa64 [r9 + 1856], zmm29",
    "vmovdqa64 [r9 + 1920], zmm30",
    "vmovdqa64 [r9 + 1984], zmm31",
    "kmovq [r9 + 2048], k0",
    "kmovq [r9 + 2056], k1",
    "kmovq [r9 + 2064], k2",
    "kmovq [r9 + 2072], k3",
    "kmovq [r9 + 2080], k4",
    "kmovq [r9 + 2088], k5",
    "kmovq [r9 + 2096], k6",
    "kmovq [r9 + 2104], k7",
    "vstmxcsr [r9 + 2112]",
    "push 0x1f80",
    "vldmxcsr [rsp]",
    "add rsp, 8",
    "vzeroupper",
    "pop r13",
    "pop r12",
    "ret",
);
