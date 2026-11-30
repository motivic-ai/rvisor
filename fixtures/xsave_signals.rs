//! x86-64 fixture: the guest's x87/SSE/AVX/AVX-512 state across signal handlers.
//!
//! Built on demand (musl-static, x86-64 only) by `crates/rvisor-warden/tests/xsave_signals.rs`,
//! which runs it natively first, so every expectation here is Linux's. It uses the widest
//! register set the CPU and `XCR0` allow (AVX-512F+BW, else AVX2, else SSE) and says which.
//!
//! - `frame`: every handler checks `uc_flags & UC_FP_XSTATE`, `_fpx_sw_bytes` (`magic1`,
//!   `xstate_size`, `extended_size`, `xfeatures`, computed from `CPUID` leaf `0xD` and `XCR0`
//!   as Linux does), `FP_XSTATE_MAGIC2` at `fpstate + xstate_size`, a clean header, and that
//!   it was entered with every vector register zero and `MXCSR = 0x1f80`.
//! - `sync`: registers live across an inline `tgkill` that delivers to this thread (often
//!   enough that a syscall-site patching backend patches the site).
//! - `modify`: the handler rewrites `xmm1`/`ymm1`/`zmm1`, `zmm17`, `k1` and `MXCSR` in its
//!   frame; `rt_sigreturn` must load them.
//! - `nested`: a handler with its own live registers takes a second signal.
//! - `altstack`: a frame on an alternate stack of exactly `AT_MINSIGSTKSZ` bytes.
//! - `async`: a second thread signals this one while it spins comparing its registers.
//! - `noreturn`: a handler that never returns, after which signals still work.
//!
//! `xsave-signals bench <n>` instead times `n` signal round trips (`crates/rvisor-warden/benches/signal_cost.rs`).
//!
//! Prints `ok <check>` lines and ends with `xsave-signals: PASS` (exit 0) or
//! `xsave-signals: FAIL <n>` (exit 1).

#![no_main]
#![allow(clippy::all)]

use core::arch::global_asm;
use core::arch::x86_64::__cpuid_count;
use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

const SIGUSR1: u64 = 10;
const SIGUSR2: u64 = 12;
const SA_SIGINFO: u64 = 4;
const SA_ONSTACK: u64 = 0x0800_0000;
const SA_RESTORER: u64 = 0x0400_0000;
const AT_MINSIGSTKSZ: u64 = 51;
/// Legacy x86-64 `MINSIGSTKSZ` enforced by Linux `sigaltstack(2)` (`ENOMEM` below this).
const MINSIGSTKSZ: u64 = 2048;
const SYS_RT_SIGACTION: i64 = 13;
const SYS_RT_SIGPROCMASK: i64 = 14;
const SYS_SCHED_YIELD: i64 = 24;
const SYS_GETPID: i64 = 39;
const SYS_SIGALTSTACK: i64 = 131;
const SYS_GETTID: i64 = 186;
const SYS_TGKILL: i64 = 234;
const SYS_EXIT_GROUP: i64 = 231;
const FP_XSTATE_MAGIC1: u32 = 0x4650_5853;
const FP_XSTATE_MAGIC2: u32 = 0x4650_5845;
const UC_FP_XSTATE: u64 = 1;
const UC_FPSTATE: usize = 224;
const ASYNC_SIGNALS: u32 = 1000;
const SYNC_ROUNDS: u64 = 64;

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
}

struct Host {
    xsave: bool,
    vx: Vx,
    xfeatures: u64,
    size: u32,
    /// `CPUID.(0xD, i).EBX`: offset of component `i` in a standard-format image.
    off: [usize; 8],
}

static mut HOST: Host = Host {
    xsave: false,
    vx: Vx::Sse,
    xfeatures: 3,
    size: 512,
    off: [0; 8],
};
/// `Vx` as a number for the handler entry stub: 0 SSE, 1 AVX, 2 AVX-512.
#[unsafe(no_mangle)]
static VX_KIND: AtomicU32 = AtomicU32::new(0);
#[unsafe(no_mangle)]
static mut ENTRY: V = V0;

static MODE: AtomicU32 = AtomicU32::new(0);
const M_SYNC: u32 = 0;
const M_MODIFY: u32 = 1;
const M_NESTED: u32 = 2;
const M_ALT: u32 = 3;
const M_NORETURN: u32 = 4;

static HITS: AtomicU32 = AtomicU32::new(0);
static FAILS: AtomicU32 = AtomicU32::new(0);
static DONE: AtomicU32 = AtomicU32::new(0);
static NESTED_BAD: AtomicU32 = AtomicU32::new(0);
static ALT_BAD: AtomicU32 = AtomicU32::new(0);
static mut ALT_SP: u64 = 0;
static mut ALT_SIZE: u64 = 0;
static mut MODIFIED: V = V0;
static mut TGID: u64 = 0;
static mut TID: u64 = 0;

#[repr(C, align(64))]
struct AltBuf([u8; 96 * 1024]);
static mut ALT_BUF: AltBuf = AltBuf([0; 96 * 1024]);

unsafe extern "C" {
    fn syscall(n: i64, ...) -> i64;
    fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
    fn getauxval(t: u64) -> u64;
    fn pthread_create(
        t: *mut usize,
        attr: *const c_void,
        f: extern "C" fn(*mut c_void) -> *mut c_void,
        arg: *mut c_void,
    ) -> c_int;
    fn pthread_join(t: usize, ret: *mut *mut c_void) -> c_int;

    fn vx_sync_sse(i: *const V, o: *mut V, tgid: u64, tid: u64, sig: u64);
    fn vx_sync_avx(i: *const V, o: *mut V, tgid: u64, tid: u64, sig: u64);
    fn vx_sync_avx512(i: *const V, o: *mut V, tgid: u64, tid: u64, sig: u64);
    fn vx_clobber_sse();
    fn vx_clobber_avx();
    fn vx_clobber_avx512();
    fn vx_spin_sse(p: *const V, done: *const AtomicU32) -> u32;
    fn vx_spin_avx(p: *const V, done: *const AtomicU32) -> u32;
    fn vx_spin_avx512(p: *const V, done: *const AtomicU32) -> u32;
    fn sig_entry();
    fn sig_restorer();
    fn bench_entry();
    fn clock_gettime(clock: c_int, ts: *mut i64) -> c_int;
}

fn host() -> &'static Host {
    unsafe { &*(&raw const HOST) }
}

fn say(s: &str) {
    unsafe { write(1, s.as_ptr().cast(), s.len()) };
}

fn fail(what: &str) {
    if FAILS.fetch_add(1, SeqCst) < 20 {
        say(&format!("FAIL {what}\n"));
    }
}

fn rd32(p: *const u8, off: usize) -> u32 {
    unsafe { p.add(off).cast::<u32>().read_unaligned() }
}

fn rd64(p: *const u8, off: usize) -> u64 {
    unsafe { p.add(off).cast::<u64>().read_unaligned() }
}

fn xgetbv0() -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { core::arch::asm!("xgetbv", in("ecx") 0, out("eax") lo, out("edx") hi) };
    u64::from(hi) << 32 | u64::from(lo)
}

fn detect() -> Host {
    let l1 = __cpuid_count(1, 0);
    let l7 = __cpuid_count(7, 0);
    if l1.ecx & (1 << 27) == 0 {
        return Host {
            xsave: false,
            vx: Vx::Sse,
            xfeatures: 3,
            size: 512,
            off: [0; 8],
        };
    }
    let xcr0 = xgetbv0();
    // Linux leaves AMX tile data (bit 18) out of signal frames unless a process asks for it.
    let xfeatures = xcr0 & !(1 << 18);
    let mut size = 576u32;
    let mut off = [0usize; 8];
    for i in 2..63 {
        if xfeatures & (1 << i) != 0 {
            let c = __cpuid_count(0xd, i);
            size = size.max(c.ebx + c.eax);
            if i < 8 {
                off[i as usize] = c.ebx as usize;
            }
        }
    }
    let avx2 = l1.ecx & (1 << 28) != 0 && l7.ebx & (1 << 5) != 0 && xcr0 & 0x6 == 0x6;
    let avx512 = avx2 && l7.ebx & (1 << 16) != 0 && l7.ebx & (1 << 30) != 0 && xcr0 & 0xe6 == 0xe6;
    let vx = if avx512 {
        Vx::Avx512
    } else if avx2 {
        Vx::Avx
    } else {
        Vx::Sse
    };
    Host {
        xsave: true,
        vx,
        xfeatures,
        size,
        off,
    }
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
    v.mxcsr = 0x1f80 | 0x2000; // round down: anything but the default
    v
}

fn same(want: &V, got: &V, k0: bool) -> Result<(), String> {
    let (n, stride) = host().vx.regs();
    for i in 0..n {
        let r = i * stride..(i + 1) * stride;
        if want.z[r.clone()] != got.z[r.clone()] {
            return Err(format!("vector register {i}: {:02x?}", &got.z[r]));
        }
    }
    if host().vx == Vx::Avx512 {
        for i in usize::from(!k0)..8 {
            if want.k[i] != got.k[i] {
                return Err(format!("k{i} = {:#x}, want {:#x}", got.k[i], want.k[i]));
            }
        }
    }
    if want.mxcsr != got.mxcsr {
        return Err(format!("mxcsr = {:#x}, want {:#x}", got.mxcsr, want.mxcsr));
    }
    Ok(())
}

fn sync_signal(i: &V, o: &mut V, sig: u64) {
    let (tgid, tid) = unsafe { (TGID, TID) };
    unsafe {
        match host().vx {
            Vx::Sse => vx_sync_sse(i, o, tgid, tid, sig),
            Vx::Avx => vx_sync_avx(i, o, tgid, tid, sig),
            Vx::Avx512 => vx_sync_avx512(i, o, tgid, tid, sig),
        }
    }
}

fn clobber() {
    unsafe {
        match host().vx {
            Vx::Sse => vx_clobber_sse(),
            Vx::Avx => vx_clobber_avx(),
            Vx::Avx512 => vx_clobber_avx512(),
        }
    }
}

fn sigaction(sig: u64, flags: u64) {
    let act: [u64; 4] = [
        sig_entry as *const () as u64,
        SA_SIGINFO | SA_RESTORER | flags,
        sig_restorer as *const () as u64,
        0,
    ];
    let rc = unsafe { syscall(SYS_RT_SIGACTION, sig, act.as_ptr(), 0usize, 8usize) };
    assert_eq!(rc, 0, "rt_sigaction");
}

fn check_entry() {
    let e = unsafe { &*(&raw const ENTRY) };
    let (n, stride) = host().vx.regs();
    if e.z[..n * stride].iter().any(|&b| b != 0) {
        fail("frame: handler entered with live vector registers");
    }
    if host().vx == Vx::Avx512 && e.k.iter().any(|&k| k != 0) {
        fail("frame: handler entered with live opmask registers");
    }
    if e.mxcsr != 0x1f80 {
        fail(&format!("frame: handler entered with mxcsr {:#x}", e.mxcsr));
    }
}

fn check_frame(uc: *const u8) {
    let h = host();
    let fp = rd64(uc, UC_FPSTATE) as *const u8;
    if fp.is_null() || fp as usize % 64 != 0 {
        return fail(&format!("frame: fpstate {fp:p}"));
    }
    if !h.xsave {
        return;
    }
    if rd64(uc, 0) & UC_FP_XSTATE == 0 {
        fail("frame: uc_flags lacks UC_FP_XSTATE");
    }
    let (magic1, ext, xfeat, xsize) = (rd32(fp, 464), rd32(fp, 468), rd64(fp, 472), rd32(fp, 480));
    if magic1 != FP_XSTATE_MAGIC1 || xsize != h.size || ext != h.size + 4 || xfeat != h.xfeatures {
        return fail(&format!(
            "frame: magic1 {magic1:#x} xstate_size {xsize} extended_size {ext} xfeatures {xfeat:#x}, \
             want xstate_size {} xfeatures {:#x}",
            h.size, h.xfeatures
        ));
    }
    if rd32(fp, xsize as usize) != FP_XSTATE_MAGIC2 {
        fail("frame: no FP_XSTATE_MAGIC2 at fpstate + xstate_size");
    }
    let (bv, comp) = (rd64(fp, 512), rd64(fp, 520));
    if bv & !xfeat != 0
        || bv & 3 != 3
        || comp != 0
        || (528..576).any(|o| unsafe { *fp.add(o) } != 0)
    {
        fail(&format!(
            "frame: header xstate_bv {bv:#x} xcomp_bv {comp:#x}"
        ));
    }
}

/// Write `MODIFIED`'s register 1 (and `zmm17`, `k1`, `MXCSR`) into the frame.
fn modify(uc: *mut u8) {
    let h = host();
    let m = unsafe { &*(&raw const MODIFIED) };
    let fp = rd64(uc, UC_FPSTATE) as *mut u8;
    let put = |off: usize, bytes: &[u8]| unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), fp.add(off), bytes.len())
    };
    let (_, stride) = h.vx.regs();
    let r1 = &m.z[stride..2 * stride];
    put(160 + 16, &r1[..16]);
    put(24, &m.mxcsr.to_le_bytes());
    let mut bv = 0;
    if h.vx != Vx::Sse {
        put(h.off[2] + 16, &r1[16..32]);
        bv |= 1 << 2;
    }
    if h.vx == Vx::Avx512 {
        put(h.off[6] + 32, &r1[32..64]);
        put(h.off[7] + 64, &m.z[17 * 64..18 * 64]);
        put(h.off[5] + 8, &m.k[1].to_le_bytes());
        bv |= 0xe0;
    }
    if h.xsave {
        let old = rd64(fp, 512);
        put(512, &(old | bv).to_le_bytes());
    }
}

extern "C" fn handler(sig: c_int, _info: *mut c_void, uc: *mut u8) {
    check_entry();
    check_frame(uc);
    match MODE.load(SeqCst) {
        M_NESTED if sig as u64 == SIGUSR1 => {
            let b = pattern(0xb0b);
            let mut o = V0;
            sync_signal(&b, &mut o, SIGUSR2);
            if same(&b, &o, true).is_err() {
                NESTED_BAD.fetch_add(1, SeqCst);
            }
        }
        M_MODIFY => modify(uc),
        M_ALT => {
            let (sp, size) = unsafe { (ALT_SP, ALT_SIZE) };
            let frame = uc as u64 - 8;
            let fp_end = rd64(uc, UC_FPSTATE) + u64::from(host().size) + 4;
            if frame < sp || fp_end > sp + size {
                ALT_BAD.fetch_add(1, SeqCst);
            }
        }
        M_NORETURN => {
            let mask: u64 = 1 << (SIGUSR1 - 1);
            unsafe { syscall(SYS_RT_SIGPROCMASK, 1i64, &mask, 0usize, 8usize) };
            HITS.fetch_add(1, SeqCst);
            escape();
        }
        _ => {}
    }
    clobber();
    HITS.fetch_add(1, SeqCst);
}

fn sync_round(name: &str, rounds: u64) {
    MODE.store(M_SYNC, SeqCst);
    let before = HITS.load(SeqCst);
    for r in 0..rounds {
        let a = pattern(r + 1);
        let mut o = V0;
        sync_signal(&a, &mut o, SIGUSR1);
        if let Err(e) = same(&a, &o, true) {
            return fail(&format!("{name} round {r}: {e}"));
        }
    }
    if HITS.load(SeqCst) - before != rounds as u32 {
        return fail(&format!(
            "{name}: {} handler runs",
            HITS.load(SeqCst) - before
        ));
    }
    say(&format!("ok {name}\n"));
}

fn modify_round() {
    MODE.store(M_MODIFY, SeqCst);
    let a = pattern(0x51);
    let m = pattern(0x52);
    unsafe { *(&raw mut MODIFIED) = m };
    let mut want = a;
    let (_, stride) = host().vx.regs();
    want.z[stride..2 * stride].copy_from_slice(&m.z[stride..2 * stride]);
    want.mxcsr = m.mxcsr ^ 0x6000; // round up
    unsafe { (*(&raw mut MODIFIED)).mxcsr = want.mxcsr };
    if host().vx == Vx::Avx512 {
        want.z[17 * 64..18 * 64].copy_from_slice(&m.z[17 * 64..18 * 64]);
        want.k[1] = m.k[1];
    }
    let mut o = V0;
    sync_signal(&a, &mut o, SIGUSR1);
    match same(&want, &o, true) {
        Ok(()) => say("ok modify\n"),
        Err(e) => fail(&format!("modify: {e}")),
    }
}

fn nested_round() {
    MODE.store(M_NESTED, SeqCst);
    let a = pattern(0xa0a);
    let mut o = V0;
    sync_signal(&a, &mut o, SIGUSR1);
    match (same(&a, &o, true), NESTED_BAD.load(SeqCst)) {
        (Ok(()), 0) => say("ok nested\n"),
        (Ok(()), _) => fail("nested: the outer handler's registers were lost"),
        (Err(e), _) => fail(&format!("nested: {e}")),
    }
}

fn altstack_round() {
    let raw_min = unsafe { getauxval(AT_MINSIGSTKSZ) };
    if raw_min == 0 {
        return fail("altstack: no AT_MINSIGSTKSZ");
    }
    // Linux x86-64 `AT_MINSIGSTKSZ` reports the signal-frame size, which on AVX2-only
    // hosts (~1536–1776 B) is smaller than legacy `MINSIGSTKSZ` (2048 B), while
    // `sigaltstack(2)` still rejects `ss_size < MINSIGSTKSZ` with `ENOMEM`.
    let size = raw_min.max(MINSIGSTKSZ);
    assert!(
        size <= 32 * 1024,
        "altstack size {size} (AT_MINSIGSTKSZ={raw_min}) exceeds ALT_BUF headroom"
    );
    let base = (&raw mut ALT_BUF).cast::<u8>() as u64 + 64 * 1024;
    unsafe {
        ALT_SP = base;
        ALT_SIZE = size;
    }
    let ss: [u64; 3] = [base, 0, size];
    let ret = unsafe { syscall(SYS_SIGALTSTACK, ss.as_ptr(), 0usize) };
    assert_eq!(
        ret,
        0,
        "SYS_SIGALTSTACK failed (ret={ret}, errno={}, AT_MINSIGSTKSZ={raw_min}, ss_size={size})",
        std::io::Error::last_os_error()
    );
    sigaction(SIGUSR1, SA_ONSTACK);
    MODE.store(M_ALT, SeqCst);
    let a = pattern(0xa17);
    let mut o = V0;
    sync_signal(&a, &mut o, SIGUSR1);
    let disable: [u64; 3] = [0, 2, 0]; // SS_DISABLE
    unsafe { syscall(SYS_SIGALTSTACK, disable.as_ptr(), 0usize) };
    sigaction(SIGUSR1, 0);
    match (same(&a, &o, true), ALT_BAD.load(SeqCst)) {
        (Ok(()), 0) => say(&format!(
            "ok altstack (AT_MINSIGSTKSZ {raw_min}, ss_size {size})\n"
        )),
        (Ok(()), _) => fail(&format!(
            "altstack: frame outside an altstack of {size} bytes (AT_MINSIGSTKSZ {raw_min})"
        )),
        (Err(e), _) => fail(&format!("altstack: {e}")),
    }
}

extern "C" fn signaller(_: *mut c_void) -> *mut c_void {
    let (tgid, tid) = unsafe { (TGID, TID) };
    for i in 0..ASYNC_SIGNALS {
        unsafe { syscall(SYS_TGKILL, tgid, tid, SIGUSR2) };
        let mut spins = 0u64;
        while HITS.load(SeqCst) <= i && DONE.load(SeqCst) == 0 {
            unsafe { syscall(SYS_SCHED_YIELD) };
            spins += 1;
            if spins > 5_000_000 {
                break;
            }
        }
    }
    DONE.store(1, SeqCst);
    core::ptr::null_mut()
}

fn async_round() {
    MODE.store(M_SYNC, SeqCst);
    HITS.store(0, SeqCst);
    let a = pattern(0xa5);
    let mut t = 0usize;
    assert_eq!(
        unsafe { pthread_create(&mut t, core::ptr::null(), signaller, core::ptr::null_mut()) },
        0
    );
    let bad = unsafe {
        match host().vx {
            Vx::Sse => vx_spin_sse(&a, &DONE),
            Vx::Avx => vx_spin_avx(&a, &DONE),
            Vx::Avx512 => vx_spin_avx512(&a, &DONE),
        }
    };
    DONE.store(1, SeqCst);
    unsafe { pthread_join(t, core::ptr::null_mut()) };
    let hits = HITS.load(SeqCst);
    match bad {
        0 if hits == ASYNC_SIGNALS => say(&format!("ok async ({hits} signals)\n")),
        0 => fail(&format!("async: {hits} of {ASYNC_SIGNALS} signals handled")),
        r => fail(&format!("async: register {r} changed after {hits} signals")),
    }
}

/// Where `noreturn`'s handler goes instead of returning: signals must still work.
fn escape() -> ! {
    sync_round("noreturn", 4);
    finish()
}

/// `bench <n>`: `n` self-signals, each delivered to an empty handler and returned from with
/// the widest vector registers live; prints the mean round trip.
fn bench(n: u64) -> ! {
    let act: [u64; 4] = [
        bench_entry as *const () as u64,
        SA_RESTORER,
        sig_restorer as *const () as u64,
        0,
    ];
    assert_eq!(
        unsafe { syscall(SYS_RT_SIGACTION, SIGUSR1, act.as_ptr(), 0usize, 8usize) },
        0
    );
    let now = || {
        let mut ts = [0i64; 2];
        unsafe { clock_gettime(1, ts.as_mut_ptr()) };
        ts[0] as u64 * 1_000_000_000 + ts[1] as u64
    };
    let a = pattern(7);
    let mut o = V0;
    for _ in 0..n / 10 + 1 {
        sync_signal(&a, &mut o, SIGUSR1);
    }
    let t0 = now();
    for _ in 0..n {
        sync_signal(&a, &mut o, SIGUSR1);
    }
    let ns = (now() - t0) as f64 / n as f64;
    say(&format!("signal_round_trip_ns: {ns:.1}\n"));
    unsafe { syscall(SYS_EXIT_GROUP, 0i64) };
    unreachable!()
}

fn finish() -> ! {
    let fails = FAILS.load(SeqCst);
    if fails == 0 {
        say("xsave-signals: PASS\n");
    } else {
        say(&format!("xsave-signals: FAIL {fails}\n"));
    }
    unsafe { syscall(SYS_EXIT_GROUP, i64::from(fails != 0)) };
    unreachable!()
}

#[unsafe(no_mangle)]
pub extern "C" fn main(argc: c_int, argv: *const *const u8) -> c_int {
    let h = detect();
    VX_KIND.store(h.vx as u32, SeqCst);
    let arg = |i: usize| {
        unsafe { std::ffi::CStr::from_ptr((*argv.add(i)).cast()) }
            .to_str()
            .unwrap()
    };
    say(&format!(
        "vector: {} xsave: {} xstate_size: {} xfeatures: {:#x}\n",
        match h.vx {
            Vx::Sse => "sse",
            Vx::Avx => "avx2",
            Vx::Avx512 => "avx512",
        },
        h.xsave,
        h.size,
        h.xfeatures
    ));
    if h.vx != Vx::Avx512 {
        say("skip avx512: the CPU or XCR0 lacks AVX-512F/BW\n");
    }
    unsafe {
        *(&raw mut HOST) = h;
        TGID = syscall(SYS_GETPID) as u64;
        TID = syscall(SYS_GETTID) as u64;
    }
    if argc >= 3 && arg(1) == "bench" {
        bench(arg(2).parse().expect("bench <signals>"));
    }
    sigaction(SIGUSR1, 0);
    sigaction(SIGUSR2, 0);

    sync_round("sync", SYNC_ROUNDS);
    modify_round();
    nested_round();
    altstack_round();
    async_round();

    MODE.store(M_NORETURN, SeqCst);
    let a = pattern(0xe5c);
    let mut o = V0;
    sync_signal(&a, &mut o, SIGUSR1);
    fail("noreturn: the handler returned");
    finish()
}

global_asm!(
    ".globl bench_entry", ".type bench_entry, @function", "bench_entry:",
    "ret",

    ".globl sig_restorer", ".type sig_restorer, @function", "sig_restorer:",
    "mov eax, 15",
    "syscall",
    "ud2",

    // SA_SIGINFO handler: snapshot the vector registers before any compiled code runs.
    ".globl sig_entry", ".type sig_entry, @function", "sig_entry:",
    "push rdi",
    "push rsi",
    "push rdx",
    "lea rdi, [rip + ENTRY]",
    "mov eax, dword ptr [rip + VX_KIND]",
    "cmp eax, 2",
    "je 4f",
    "cmp eax, 1",
    "je 5f",
    "call vx_snap_sse",
    "jmp 6f",
    "4:",
    "call vx_snap_avx512",
    "jmp 6f",
    "5:",
    "call vx_snap_avx",
    "6:",
    "pop rdx",
    "pop rsi",
    "pop rdi",
    "jmp {handler}",

    ".globl vx_sync_sse", ".type vx_sync_sse, @function", "vx_sync_sse:",
    "mov r9, rsi",
    "movdqa xmm0, [rdi + 0]",
    "movdqa xmm1, [rdi + 16]",
    "movdqa xmm2, [rdi + 32]",
    "movdqa xmm3, [rdi + 48]",
    "movdqa xmm4, [rdi + 64]",
    "movdqa xmm5, [rdi + 80]",
    "movdqa xmm6, [rdi + 96]",
    "movdqa xmm7, [rdi + 112]",
    "movdqa xmm8, [rdi + 128]",
    "movdqa xmm9, [rdi + 144]",
    "movdqa xmm10, [rdi + 160]",
    "movdqa xmm11, [rdi + 176]",
    "movdqa xmm12, [rdi + 192]",
    "movdqa xmm13, [rdi + 208]",
    "movdqa xmm14, [rdi + 224]",
    "movdqa xmm15, [rdi + 240]",
    "ldmxcsr [rdi + 2112]",
    "mov rdi, rdx",
    "mov rsi, rcx",
    "mov rdx, r8",
    "mov eax, 234",
    "syscall",
    "movdqa [r9 + 0], xmm0",
    "movdqa [r9 + 16], xmm1",
    "movdqa [r9 + 32], xmm2",
    "movdqa [r9 + 48], xmm3",
    "movdqa [r9 + 64], xmm4",
    "movdqa [r9 + 80], xmm5",
    "movdqa [r9 + 96], xmm6",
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
    ".globl vx_clobber_sse", ".type vx_clobber_sse, @function", "vx_clobber_sse:",
    "pcmpeqd xmm0, xmm0",
    "pcmpeqd xmm1, xmm1",
    "pcmpeqd xmm2, xmm2",
    "pcmpeqd xmm3, xmm3",
    "pcmpeqd xmm4, xmm4",
    "pcmpeqd xmm5, xmm5",
    "pcmpeqd xmm6, xmm6",
    "pcmpeqd xmm7, xmm7",
    "pcmpeqd xmm8, xmm8",
    "pcmpeqd xmm9, xmm9",
    "pcmpeqd xmm10, xmm10",
    "pcmpeqd xmm11, xmm11",
    "pcmpeqd xmm12, xmm12",
    "pcmpeqd xmm13, xmm13",
    "pcmpeqd xmm14, xmm14",
    "pcmpeqd xmm15, xmm15",
    "push 0x7f80",
    "ldmxcsr [rsp]",
    "add rsp, 8",
    "ret",
    ".globl vx_snap_sse", ".type vx_snap_sse, @function", "vx_snap_sse:",
    "movdqa [rdi + 0], xmm0",
    "movdqa [rdi + 16], xmm1",
    "movdqa [rdi + 32], xmm2",
    "movdqa [rdi + 48], xmm3",
    "movdqa [rdi + 64], xmm4",
    "movdqa [rdi + 80], xmm5",
    "movdqa [rdi + 96], xmm6",
    "movdqa [rdi + 112], xmm7",
    "movdqa [rdi + 128], xmm8",
    "movdqa [rdi + 144], xmm9",
    "movdqa [rdi + 160], xmm10",
    "movdqa [rdi + 176], xmm11",
    "movdqa [rdi + 192], xmm12",
    "movdqa [rdi + 208], xmm13",
    "movdqa [rdi + 224], xmm14",
    "movdqa [rdi + 240], xmm15",
    "stmxcsr [rdi + 2112]",
    "ret",
    ".globl vx_spin_sse", ".type vx_spin_sse, @function", "vx_spin_sse:",
    "movdqa xmm0, [rdi + 0]",
    "movdqa xmm1, [rdi + 16]",
    "movdqa xmm2, [rdi + 32]",
    "movdqa xmm3, [rdi + 48]",
    "movdqa xmm4, [rdi + 64]",
    "movdqa xmm5, [rdi + 80]",
    "movdqa xmm6, [rdi + 96]",
    "movdqa xmm7, [rdi + 112]",
    "movdqa xmm8, [rdi + 128]",
    "movdqa xmm9, [rdi + 144]",
    "movdqa xmm10, [rdi + 160]",
    "movdqa xmm11, [rdi + 176]",
    "movdqa xmm12, [rdi + 192]",
    "movdqa xmm13, [rdi + 208]",
    "movdqa xmm14, [rdi + 224]",
    "ldmxcsr [rdi + 2112]",
    "2:",
    "movdqa xmm15, xmm0",
    "pcmpeqb xmm15, [rdi + 0]",
    "pmovmskb eax, xmm15",
    "cmp eax, 0xffff",
    "mov edx, 1",
    "jne 3f",
    "movdqa xmm15, xmm1",
    "pcmpeqb xmm15, [rdi + 16]",
    "pmovmskb eax, xmm15",
    "cmp eax, 0xffff",
    "mov edx, 2",
    "jne 3f",
    "movdqa xmm15, xmm2",
    "pcmpeqb xmm15, [rdi + 32]",
    "pmovmskb eax, xmm15",
    "cmp eax, 0xffff",
    "mov edx, 3",
    "jne 3f",
    "movdqa xmm15, xmm3",
    "pcmpeqb xmm15, [rdi + 48]",
    "pmovmskb eax, xmm15",
    "cmp eax, 0xffff",
    "mov edx, 4",
    "jne 3f",
    "movdqa xmm15, xmm4",
    "pcmpeqb xmm15, [rdi + 64]",
    "pmovmskb eax, xmm15",
    "cmp eax, 0xffff",
    "mov edx, 5",
    "jne 3f",
    "movdqa xmm15, xmm5",
    "pcmpeqb xmm15, [rdi + 80]",
    "pmovmskb eax, xmm15",
    "cmp eax, 0xffff",
    "mov edx, 6",
    "jne 3f",
    "movdqa xmm15, xmm6",
    "pcmpeqb xmm15, [rdi + 96]",
    "pmovmskb eax, xmm15",
    "cmp eax, 0xffff",
    "mov edx, 7",
    "jne 3f",
    "movdqa xmm15, xmm7",
    "pcmpeqb xmm15, [rdi + 112]",
    "pmovmskb eax, xmm15",
    "cmp eax, 0xffff",
    "mov edx, 8",
    "jne 3f",
    "movdqa xmm15, xmm8",
    "pcmpeqb xmm15, [rdi + 128]",
    "pmovmskb eax, xmm15",
    "cmp eax, 0xffff",
    "mov edx, 9",
    "jne 3f",
    "movdqa xmm15, xmm9",
    "pcmpeqb xmm15, [rdi + 144]",
    "pmovmskb eax, xmm15",
    "cmp eax, 0xffff",
    "mov edx, 10",
    "jne 3f",
    "movdqa xmm15, xmm10",
    "pcmpeqb xmm15, [rdi + 160]",
    "pmovmskb eax, xmm15",
    "cmp eax, 0xffff",
    "mov edx, 11",
    "jne 3f",
    "movdqa xmm15, xmm11",
    "pcmpeqb xmm15, [rdi + 176]",
    "pmovmskb eax, xmm15",
    "cmp eax, 0xffff",
    "mov edx, 12",
    "jne 3f",
    "movdqa xmm15, xmm12",
    "pcmpeqb xmm15, [rdi + 192]",
    "pmovmskb eax, xmm15",
    "cmp eax, 0xffff",
    "mov edx, 13",
    "jne 3f",
    "movdqa xmm15, xmm13",
    "pcmpeqb xmm15, [rdi + 208]",
    "pmovmskb eax, xmm15",
    "cmp eax, 0xffff",
    "mov edx, 14",
    "jne 3f",
    "movdqa xmm15, xmm14",
    "pcmpeqb xmm15, [rdi + 224]",
    "pmovmskb eax, xmm15",
    "cmp eax, 0xffff",
    "mov edx, 15",
    "jne 3f",
    "stmxcsr [rsp - 8]",
    "mov eax, [rsp - 8]",
    "cmp eax, [rdi + 2112]",
    "mov edx, 200",
    "jne 3f",
    "cmp dword ptr [rsi], 0",
    "je 2b",
    "xor edx, edx",
    "3:",
    "mov eax, edx",
    "push 0x1f80",
    "ldmxcsr [rsp]",
    "add rsp, 8",
    "ret",
    ".globl vx_sync_avx", ".type vx_sync_avx, @function", "vx_sync_avx:",
    "mov r9, rsi",
    "vmovdqu ymm0, [rdi + 0]",
    "vmovdqu ymm1, [rdi + 32]",
    "vmovdqu ymm2, [rdi + 64]",
    "vmovdqu ymm3, [rdi + 96]",
    "vmovdqu ymm4, [rdi + 128]",
    "vmovdqu ymm5, [rdi + 160]",
    "vmovdqu ymm6, [rdi + 192]",
    "vmovdqu ymm7, [rdi + 224]",
    "vmovdqu ymm8, [rdi + 256]",
    "vmovdqu ymm9, [rdi + 288]",
    "vmovdqu ymm10, [rdi + 320]",
    "vmovdqu ymm11, [rdi + 352]",
    "vmovdqu ymm12, [rdi + 384]",
    "vmovdqu ymm13, [rdi + 416]",
    "vmovdqu ymm14, [rdi + 448]",
    "vmovdqu ymm15, [rdi + 480]",
    "ldmxcsr [rdi + 2112]",
    "mov rdi, rdx",
    "mov rsi, rcx",
    "mov rdx, r8",
    "mov eax, 234",
    "syscall",
    "vmovdqu [r9 + 0], ymm0",
    "vmovdqu [r9 + 32], ymm1",
    "vmovdqu [r9 + 64], ymm2",
    "vmovdqu [r9 + 96], ymm3",
    "vmovdqu [r9 + 128], ymm4",
    "vmovdqu [r9 + 160], ymm5",
    "vmovdqu [r9 + 192], ymm6",
    "vmovdqu [r9 + 224], ymm7",
    "vmovdqu [r9 + 256], ymm8",
    "vmovdqu [r9 + 288], ymm9",
    "vmovdqu [r9 + 320], ymm10",
    "vmovdqu [r9 + 352], ymm11",
    "vmovdqu [r9 + 384], ymm12",
    "vmovdqu [r9 + 416], ymm13",
    "vmovdqu [r9 + 448], ymm14",
    "vmovdqu [r9 + 480], ymm15",
    "stmxcsr [r9 + 2112]",
    "push 0x1f80",
    "ldmxcsr [rsp]",
    "add rsp, 8",
    "vzeroupper",
    "ret",
    ".globl vx_clobber_avx", ".type vx_clobber_avx, @function", "vx_clobber_avx:",
    "vpcmpeqd ymm0, ymm0, ymm0",
    "vpcmpeqd ymm1, ymm1, ymm1",
    "vpcmpeqd ymm2, ymm2, ymm2",
    "vpcmpeqd ymm3, ymm3, ymm3",
    "vpcmpeqd ymm4, ymm4, ymm4",
    "vpcmpeqd ymm5, ymm5, ymm5",
    "vpcmpeqd ymm6, ymm6, ymm6",
    "vpcmpeqd ymm7, ymm7, ymm7",
    "vpcmpeqd ymm8, ymm8, ymm8",
    "vpcmpeqd ymm9, ymm9, ymm9",
    "vpcmpeqd ymm10, ymm10, ymm10",
    "vpcmpeqd ymm11, ymm11, ymm11",
    "vpcmpeqd ymm12, ymm12, ymm12",
    "vpcmpeqd ymm13, ymm13, ymm13",
    "vpcmpeqd ymm14, ymm14, ymm14",
    "vpcmpeqd ymm15, ymm15, ymm15",
    "push 0x7f80",
    "ldmxcsr [rsp]",
    "add rsp, 8",
    "ret",
    ".globl vx_snap_avx", ".type vx_snap_avx, @function", "vx_snap_avx:",
    "vmovdqu [rdi + 0], ymm0",
    "vmovdqu [rdi + 32], ymm1",
    "vmovdqu [rdi + 64], ymm2",
    "vmovdqu [rdi + 96], ymm3",
    "vmovdqu [rdi + 128], ymm4",
    "vmovdqu [rdi + 160], ymm5",
    "vmovdqu [rdi + 192], ymm6",
    "vmovdqu [rdi + 224], ymm7",
    "vmovdqu [rdi + 256], ymm8",
    "vmovdqu [rdi + 288], ymm9",
    "vmovdqu [rdi + 320], ymm10",
    "vmovdqu [rdi + 352], ymm11",
    "vmovdqu [rdi + 384], ymm12",
    "vmovdqu [rdi + 416], ymm13",
    "vmovdqu [rdi + 448], ymm14",
    "vmovdqu [rdi + 480], ymm15",
    "stmxcsr [rdi + 2112]",
    "ret",
    ".globl vx_spin_avx", ".type vx_spin_avx, @function", "vx_spin_avx:",
    "vmovdqu ymm0, [rdi + 0]",
    "vmovdqu ymm1, [rdi + 32]",
    "vmovdqu ymm2, [rdi + 64]",
    "vmovdqu ymm3, [rdi + 96]",
    "vmovdqu ymm4, [rdi + 128]",
    "vmovdqu ymm5, [rdi + 160]",
    "vmovdqu ymm6, [rdi + 192]",
    "vmovdqu ymm7, [rdi + 224]",
    "vmovdqu ymm8, [rdi + 256]",
    "vmovdqu ymm9, [rdi + 288]",
    "vmovdqu ymm10, [rdi + 320]",
    "vmovdqu ymm11, [rdi + 352]",
    "vmovdqu ymm12, [rdi + 384]",
    "vmovdqu ymm13, [rdi + 416]",
    "vmovdqu ymm14, [rdi + 448]",
    "ldmxcsr [rdi + 2112]",
    "2:",
    "vpcmpeqb ymm15, ymm0, [rdi + 0]",
    "vpmovmskb eax, ymm15",
    "cmp eax, -1",
    "mov edx, 1",
    "jne 3f",
    "vpcmpeqb ymm15, ymm1, [rdi + 32]",
    "vpmovmskb eax, ymm15",
    "cmp eax, -1",
    "mov edx, 2",
    "jne 3f",
    "vpcmpeqb ymm15, ymm2, [rdi + 64]",
    "vpmovmskb eax, ymm15",
    "cmp eax, -1",
    "mov edx, 3",
    "jne 3f",
    "vpcmpeqb ymm15, ymm3, [rdi + 96]",
    "vpmovmskb eax, ymm15",
    "cmp eax, -1",
    "mov edx, 4",
    "jne 3f",
    "vpcmpeqb ymm15, ymm4, [rdi + 128]",
    "vpmovmskb eax, ymm15",
    "cmp eax, -1",
    "mov edx, 5",
    "jne 3f",
    "vpcmpeqb ymm15, ymm5, [rdi + 160]",
    "vpmovmskb eax, ymm15",
    "cmp eax, -1",
    "mov edx, 6",
    "jne 3f",
    "vpcmpeqb ymm15, ymm6, [rdi + 192]",
    "vpmovmskb eax, ymm15",
    "cmp eax, -1",
    "mov edx, 7",
    "jne 3f",
    "vpcmpeqb ymm15, ymm7, [rdi + 224]",
    "vpmovmskb eax, ymm15",
    "cmp eax, -1",
    "mov edx, 8",
    "jne 3f",
    "vpcmpeqb ymm15, ymm8, [rdi + 256]",
    "vpmovmskb eax, ymm15",
    "cmp eax, -1",
    "mov edx, 9",
    "jne 3f",
    "vpcmpeqb ymm15, ymm9, [rdi + 288]",
    "vpmovmskb eax, ymm15",
    "cmp eax, -1",
    "mov edx, 10",
    "jne 3f",
    "vpcmpeqb ymm15, ymm10, [rdi + 320]",
    "vpmovmskb eax, ymm15",
    "cmp eax, -1",
    "mov edx, 11",
    "jne 3f",
    "vpcmpeqb ymm15, ymm11, [rdi + 352]",
    "vpmovmskb eax, ymm15",
    "cmp eax, -1",
    "mov edx, 12",
    "jne 3f",
    "vpcmpeqb ymm15, ymm12, [rdi + 384]",
    "vpmovmskb eax, ymm15",
    "cmp eax, -1",
    "mov edx, 13",
    "jne 3f",
    "vpcmpeqb ymm15, ymm13, [rdi + 416]",
    "vpmovmskb eax, ymm15",
    "cmp eax, -1",
    "mov edx, 14",
    "jne 3f",
    "vpcmpeqb ymm15, ymm14, [rdi + 448]",
    "vpmovmskb eax, ymm15",
    "cmp eax, -1",
    "mov edx, 15",
    "jne 3f",
    "stmxcsr [rsp - 8]",
    "mov eax, [rsp - 8]",
    "cmp eax, [rdi + 2112]",
    "mov edx, 200",
    "jne 3f",
    "cmp dword ptr [rsi], 0",
    "je 2b",
    "xor edx, edx",
    "3:",
    "mov eax, edx",
    "push 0x1f80",
    "ldmxcsr [rsp]",
    "add rsp, 8",
    "vzeroupper",
    "ret",
    ".globl vx_sync_avx512", ".type vx_sync_avx512, @function", "vx_sync_avx512:",
    "mov r9, rsi",
    "vmovdqu64 zmm0, [rdi + 0]",
    "vmovdqu64 zmm1, [rdi + 64]",
    "vmovdqu64 zmm2, [rdi + 128]",
    "vmovdqu64 zmm3, [rdi + 192]",
    "vmovdqu64 zmm4, [rdi + 256]",
    "vmovdqu64 zmm5, [rdi + 320]",
    "vmovdqu64 zmm6, [rdi + 384]",
    "vmovdqu64 zmm7, [rdi + 448]",
    "vmovdqu64 zmm8, [rdi + 512]",
    "vmovdqu64 zmm9, [rdi + 576]",
    "vmovdqu64 zmm10, [rdi + 640]",
    "vmovdqu64 zmm11, [rdi + 704]",
    "vmovdqu64 zmm12, [rdi + 768]",
    "vmovdqu64 zmm13, [rdi + 832]",
    "vmovdqu64 zmm14, [rdi + 896]",
    "vmovdqu64 zmm15, [rdi + 960]",
    "vmovdqu64 zmm16, [rdi + 1024]",
    "vmovdqu64 zmm17, [rdi + 1088]",
    "vmovdqu64 zmm18, [rdi + 1152]",
    "vmovdqu64 zmm19, [rdi + 1216]",
    "vmovdqu64 zmm20, [rdi + 1280]",
    "vmovdqu64 zmm21, [rdi + 1344]",
    "vmovdqu64 zmm22, [rdi + 1408]",
    "vmovdqu64 zmm23, [rdi + 1472]",
    "vmovdqu64 zmm24, [rdi + 1536]",
    "vmovdqu64 zmm25, [rdi + 1600]",
    "vmovdqu64 zmm26, [rdi + 1664]",
    "vmovdqu64 zmm27, [rdi + 1728]",
    "vmovdqu64 zmm28, [rdi + 1792]",
    "vmovdqu64 zmm29, [rdi + 1856]",
    "vmovdqu64 zmm30, [rdi + 1920]",
    "vmovdqu64 zmm31, [rdi + 1984]",
    "kmovq k0, [rdi + 2048]",
    "kmovq k1, [rdi + 2056]",
    "kmovq k2, [rdi + 2064]",
    "kmovq k3, [rdi + 2072]",
    "kmovq k4, [rdi + 2080]",
    "kmovq k5, [rdi + 2088]",
    "kmovq k6, [rdi + 2096]",
    "kmovq k7, [rdi + 2104]",
    "ldmxcsr [rdi + 2112]",
    "mov rdi, rdx",
    "mov rsi, rcx",
    "mov rdx, r8",
    "mov eax, 234",
    "syscall",
    "vmovdqu64 [r9 + 0], zmm0",
    "vmovdqu64 [r9 + 64], zmm1",
    "vmovdqu64 [r9 + 128], zmm2",
    "vmovdqu64 [r9 + 192], zmm3",
    "vmovdqu64 [r9 + 256], zmm4",
    "vmovdqu64 [r9 + 320], zmm5",
    "vmovdqu64 [r9 + 384], zmm6",
    "vmovdqu64 [r9 + 448], zmm7",
    "vmovdqu64 [r9 + 512], zmm8",
    "vmovdqu64 [r9 + 576], zmm9",
    "vmovdqu64 [r9 + 640], zmm10",
    "vmovdqu64 [r9 + 704], zmm11",
    "vmovdqu64 [r9 + 768], zmm12",
    "vmovdqu64 [r9 + 832], zmm13",
    "vmovdqu64 [r9 + 896], zmm14",
    "vmovdqu64 [r9 + 960], zmm15",
    "vmovdqu64 [r9 + 1024], zmm16",
    "vmovdqu64 [r9 + 1088], zmm17",
    "vmovdqu64 [r9 + 1152], zmm18",
    "vmovdqu64 [r9 + 1216], zmm19",
    "vmovdqu64 [r9 + 1280], zmm20",
    "vmovdqu64 [r9 + 1344], zmm21",
    "vmovdqu64 [r9 + 1408], zmm22",
    "vmovdqu64 [r9 + 1472], zmm23",
    "vmovdqu64 [r9 + 1536], zmm24",
    "vmovdqu64 [r9 + 1600], zmm25",
    "vmovdqu64 [r9 + 1664], zmm26",
    "vmovdqu64 [r9 + 1728], zmm27",
    "vmovdqu64 [r9 + 1792], zmm28",
    "vmovdqu64 [r9 + 1856], zmm29",
    "vmovdqu64 [r9 + 1920], zmm30",
    "vmovdqu64 [r9 + 1984], zmm31",
    "kmovq [r9 + 2048], k0",
    "kmovq [r9 + 2056], k1",
    "kmovq [r9 + 2064], k2",
    "kmovq [r9 + 2072], k3",
    "kmovq [r9 + 2080], k4",
    "kmovq [r9 + 2088], k5",
    "kmovq [r9 + 2096], k6",
    "kmovq [r9 + 2104], k7",
    "stmxcsr [r9 + 2112]",
    "push 0x1f80",
    "ldmxcsr [rsp]",
    "add rsp, 8",
    "vzeroupper",
    "ret",
    ".globl vx_clobber_avx512", ".type vx_clobber_avx512, @function", "vx_clobber_avx512:",
    "vpternlogd zmm0, zmm0, zmm0, 0xff",
    "vpternlogd zmm1, zmm1, zmm1, 0xff",
    "vpternlogd zmm2, zmm2, zmm2, 0xff",
    "vpternlogd zmm3, zmm3, zmm3, 0xff",
    "vpternlogd zmm4, zmm4, zmm4, 0xff",
    "vpternlogd zmm5, zmm5, zmm5, 0xff",
    "vpternlogd zmm6, zmm6, zmm6, 0xff",
    "vpternlogd zmm7, zmm7, zmm7, 0xff",
    "vpternlogd zmm8, zmm8, zmm8, 0xff",
    "vpternlogd zmm9, zmm9, zmm9, 0xff",
    "vpternlogd zmm10, zmm10, zmm10, 0xff",
    "vpternlogd zmm11, zmm11, zmm11, 0xff",
    "vpternlogd zmm12, zmm12, zmm12, 0xff",
    "vpternlogd zmm13, zmm13, zmm13, 0xff",
    "vpternlogd zmm14, zmm14, zmm14, 0xff",
    "vpternlogd zmm15, zmm15, zmm15, 0xff",
    "vpternlogd zmm16, zmm16, zmm16, 0xff",
    "vpternlogd zmm17, zmm17, zmm17, 0xff",
    "vpternlogd zmm18, zmm18, zmm18, 0xff",
    "vpternlogd zmm19, zmm19, zmm19, 0xff",
    "vpternlogd zmm20, zmm20, zmm20, 0xff",
    "vpternlogd zmm21, zmm21, zmm21, 0xff",
    "vpternlogd zmm22, zmm22, zmm22, 0xff",
    "vpternlogd zmm23, zmm23, zmm23, 0xff",
    "vpternlogd zmm24, zmm24, zmm24, 0xff",
    "vpternlogd zmm25, zmm25, zmm25, 0xff",
    "vpternlogd zmm26, zmm26, zmm26, 0xff",
    "vpternlogd zmm27, zmm27, zmm27, 0xff",
    "vpternlogd zmm28, zmm28, zmm28, 0xff",
    "vpternlogd zmm29, zmm29, zmm29, 0xff",
    "vpternlogd zmm30, zmm30, zmm30, 0xff",
    "vpternlogd zmm31, zmm31, zmm31, 0xff",
    "kxnorq k0, k0, k0",
    "kxnorq k1, k1, k1",
    "kxnorq k2, k2, k2",
    "kxnorq k3, k3, k3",
    "kxnorq k4, k4, k4",
    "kxnorq k5, k5, k5",
    "kxnorq k6, k6, k6",
    "kxnorq k7, k7, k7",
    "push 0x7f80",
    "ldmxcsr [rsp]",
    "add rsp, 8",
    "ret",
    ".globl vx_snap_avx512", ".type vx_snap_avx512, @function", "vx_snap_avx512:",
    "vmovdqu64 [rdi + 0], zmm0",
    "vmovdqu64 [rdi + 64], zmm1",
    "vmovdqu64 [rdi + 128], zmm2",
    "vmovdqu64 [rdi + 192], zmm3",
    "vmovdqu64 [rdi + 256], zmm4",
    "vmovdqu64 [rdi + 320], zmm5",
    "vmovdqu64 [rdi + 384], zmm6",
    "vmovdqu64 [rdi + 448], zmm7",
    "vmovdqu64 [rdi + 512], zmm8",
    "vmovdqu64 [rdi + 576], zmm9",
    "vmovdqu64 [rdi + 640], zmm10",
    "vmovdqu64 [rdi + 704], zmm11",
    "vmovdqu64 [rdi + 768], zmm12",
    "vmovdqu64 [rdi + 832], zmm13",
    "vmovdqu64 [rdi + 896], zmm14",
    "vmovdqu64 [rdi + 960], zmm15",
    "vmovdqu64 [rdi + 1024], zmm16",
    "vmovdqu64 [rdi + 1088], zmm17",
    "vmovdqu64 [rdi + 1152], zmm18",
    "vmovdqu64 [rdi + 1216], zmm19",
    "vmovdqu64 [rdi + 1280], zmm20",
    "vmovdqu64 [rdi + 1344], zmm21",
    "vmovdqu64 [rdi + 1408], zmm22",
    "vmovdqu64 [rdi + 1472], zmm23",
    "vmovdqu64 [rdi + 1536], zmm24",
    "vmovdqu64 [rdi + 1600], zmm25",
    "vmovdqu64 [rdi + 1664], zmm26",
    "vmovdqu64 [rdi + 1728], zmm27",
    "vmovdqu64 [rdi + 1792], zmm28",
    "vmovdqu64 [rdi + 1856], zmm29",
    "vmovdqu64 [rdi + 1920], zmm30",
    "vmovdqu64 [rdi + 1984], zmm31",
    "kmovq [rdi + 2048], k0",
    "kmovq [rdi + 2056], k1",
    "kmovq [rdi + 2064], k2",
    "kmovq [rdi + 2072], k3",
    "kmovq [rdi + 2080], k4",
    "kmovq [rdi + 2088], k5",
    "kmovq [rdi + 2096], k6",
    "kmovq [rdi + 2104], k7",
    "stmxcsr [rdi + 2112]",
    "ret",
    ".globl vx_spin_avx512", ".type vx_spin_avx512, @function", "vx_spin_avx512:",
    "vmovdqu64 zmm0, [rdi + 0]",
    "vmovdqu64 zmm1, [rdi + 64]",
    "vmovdqu64 zmm2, [rdi + 128]",
    "vmovdqu64 zmm3, [rdi + 192]",
    "vmovdqu64 zmm4, [rdi + 256]",
    "vmovdqu64 zmm5, [rdi + 320]",
    "vmovdqu64 zmm6, [rdi + 384]",
    "vmovdqu64 zmm7, [rdi + 448]",
    "vmovdqu64 zmm8, [rdi + 512]",
    "vmovdqu64 zmm9, [rdi + 576]",
    "vmovdqu64 zmm10, [rdi + 640]",
    "vmovdqu64 zmm11, [rdi + 704]",
    "vmovdqu64 zmm12, [rdi + 768]",
    "vmovdqu64 zmm13, [rdi + 832]",
    "vmovdqu64 zmm14, [rdi + 896]",
    "vmovdqu64 zmm15, [rdi + 960]",
    "vmovdqu64 zmm16, [rdi + 1024]",
    "vmovdqu64 zmm17, [rdi + 1088]",
    "vmovdqu64 zmm18, [rdi + 1152]",
    "vmovdqu64 zmm19, [rdi + 1216]",
    "vmovdqu64 zmm20, [rdi + 1280]",
    "vmovdqu64 zmm21, [rdi + 1344]",
    "vmovdqu64 zmm22, [rdi + 1408]",
    "vmovdqu64 zmm23, [rdi + 1472]",
    "vmovdqu64 zmm24, [rdi + 1536]",
    "vmovdqu64 zmm25, [rdi + 1600]",
    "vmovdqu64 zmm26, [rdi + 1664]",
    "vmovdqu64 zmm27, [rdi + 1728]",
    "vmovdqu64 zmm28, [rdi + 1792]",
    "vmovdqu64 zmm29, [rdi + 1856]",
    "vmovdqu64 zmm30, [rdi + 1920]",
    "vmovdqu64 zmm31, [rdi + 1984]",
    "kmovq k0, [rdi + 2048]",
    "kmovq k1, [rdi + 2056]",
    "kmovq k2, [rdi + 2064]",
    "kmovq k3, [rdi + 2072]",
    "kmovq k4, [rdi + 2080]",
    "kmovq k5, [rdi + 2088]",
    "kmovq k6, [rdi + 2096]",
    "kmovq k7, [rdi + 2104]",
    "ldmxcsr [rdi + 2112]",
    "2:",
    "vpcmpq k0, zmm0, [rdi + 0], 4",
    "kortestw k0, k0",
    "mov edx, 1",
    "jnz 3f",
    "vpcmpq k0, zmm1, [rdi + 64], 4",
    "kortestw k0, k0",
    "mov edx, 2",
    "jnz 3f",
    "vpcmpq k0, zmm2, [rdi + 128], 4",
    "kortestw k0, k0",
    "mov edx, 3",
    "jnz 3f",
    "vpcmpq k0, zmm3, [rdi + 192], 4",
    "kortestw k0, k0",
    "mov edx, 4",
    "jnz 3f",
    "vpcmpq k0, zmm4, [rdi + 256], 4",
    "kortestw k0, k0",
    "mov edx, 5",
    "jnz 3f",
    "vpcmpq k0, zmm5, [rdi + 320], 4",
    "kortestw k0, k0",
    "mov edx, 6",
    "jnz 3f",
    "vpcmpq k0, zmm6, [rdi + 384], 4",
    "kortestw k0, k0",
    "mov edx, 7",
    "jnz 3f",
    "vpcmpq k0, zmm7, [rdi + 448], 4",
    "kortestw k0, k0",
    "mov edx, 8",
    "jnz 3f",
    "vpcmpq k0, zmm8, [rdi + 512], 4",
    "kortestw k0, k0",
    "mov edx, 9",
    "jnz 3f",
    "vpcmpq k0, zmm9, [rdi + 576], 4",
    "kortestw k0, k0",
    "mov edx, 10",
    "jnz 3f",
    "vpcmpq k0, zmm10, [rdi + 640], 4",
    "kortestw k0, k0",
    "mov edx, 11",
    "jnz 3f",
    "vpcmpq k0, zmm11, [rdi + 704], 4",
    "kortestw k0, k0",
    "mov edx, 12",
    "jnz 3f",
    "vpcmpq k0, zmm12, [rdi + 768], 4",
    "kortestw k0, k0",
    "mov edx, 13",
    "jnz 3f",
    "vpcmpq k0, zmm13, [rdi + 832], 4",
    "kortestw k0, k0",
    "mov edx, 14",
    "jnz 3f",
    "vpcmpq k0, zmm14, [rdi + 896], 4",
    "kortestw k0, k0",
    "mov edx, 15",
    "jnz 3f",
    "vpcmpq k0, zmm15, [rdi + 960], 4",
    "kortestw k0, k0",
    "mov edx, 16",
    "jnz 3f",
    "vpcmpq k0, zmm16, [rdi + 1024], 4",
    "kortestw k0, k0",
    "mov edx, 17",
    "jnz 3f",
    "vpcmpq k0, zmm17, [rdi + 1088], 4",
    "kortestw k0, k0",
    "mov edx, 18",
    "jnz 3f",
    "vpcmpq k0, zmm18, [rdi + 1152], 4",
    "kortestw k0, k0",
    "mov edx, 19",
    "jnz 3f",
    "vpcmpq k0, zmm19, [rdi + 1216], 4",
    "kortestw k0, k0",
    "mov edx, 20",
    "jnz 3f",
    "vpcmpq k0, zmm20, [rdi + 1280], 4",
    "kortestw k0, k0",
    "mov edx, 21",
    "jnz 3f",
    "vpcmpq k0, zmm21, [rdi + 1344], 4",
    "kortestw k0, k0",
    "mov edx, 22",
    "jnz 3f",
    "vpcmpq k0, zmm22, [rdi + 1408], 4",
    "kortestw k0, k0",
    "mov edx, 23",
    "jnz 3f",
    "vpcmpq k0, zmm23, [rdi + 1472], 4",
    "kortestw k0, k0",
    "mov edx, 24",
    "jnz 3f",
    "vpcmpq k0, zmm24, [rdi + 1536], 4",
    "kortestw k0, k0",
    "mov edx, 25",
    "jnz 3f",
    "vpcmpq k0, zmm25, [rdi + 1600], 4",
    "kortestw k0, k0",
    "mov edx, 26",
    "jnz 3f",
    "vpcmpq k0, zmm26, [rdi + 1664], 4",
    "kortestw k0, k0",
    "mov edx, 27",
    "jnz 3f",
    "vpcmpq k0, zmm27, [rdi + 1728], 4",
    "kortestw k0, k0",
    "mov edx, 28",
    "jnz 3f",
    "vpcmpq k0, zmm28, [rdi + 1792], 4",
    "kortestw k0, k0",
    "mov edx, 29",
    "jnz 3f",
    "vpcmpq k0, zmm29, [rdi + 1856], 4",
    "kortestw k0, k0",
    "mov edx, 30",
    "jnz 3f",
    "vpcmpq k0, zmm30, [rdi + 1920], 4",
    "kortestw k0, k0",
    "mov edx, 31",
    "jnz 3f",
    "vpcmpq k0, zmm31, [rdi + 1984], 4",
    "kortestw k0, k0",
    "mov edx, 32",
    "jnz 3f",
    "kmovq rax, k1",
    "cmp rax, [rdi + 2056]",
    "mov edx, 101",
    "jne 3f",
    "kmovq rax, k2",
    "cmp rax, [rdi + 2064]",
    "mov edx, 102",
    "jne 3f",
    "kmovq rax, k3",
    "cmp rax, [rdi + 2072]",
    "mov edx, 103",
    "jne 3f",
    "kmovq rax, k4",
    "cmp rax, [rdi + 2080]",
    "mov edx, 104",
    "jne 3f",
    "kmovq rax, k5",
    "cmp rax, [rdi + 2088]",
    "mov edx, 105",
    "jne 3f",
    "kmovq rax, k6",
    "cmp rax, [rdi + 2096]",
    "mov edx, 106",
    "jne 3f",
    "kmovq rax, k7",
    "cmp rax, [rdi + 2104]",
    "mov edx, 107",
    "jne 3f",
    "stmxcsr [rsp - 8]",
    "mov eax, [rsp - 8]",
    "cmp eax, [rdi + 2112]",
    "mov edx, 200",
    "jne 3f",
    "cmp dword ptr [rsi], 0",
    "je 2b",
    "xor edx, edx",
    "3:",
    "mov eax, edx",
    "push 0x1f80",
    "ldmxcsr [rsp]",
    "add rsp, 8",
    "vzeroupper",
    "ret",
    handler = sym handler,
);
