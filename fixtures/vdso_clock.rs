//! Fixture: musl-static guest reading `CLOCK_MONOTONIC`.
//!
//! Built by `cargo xtask fixtures`. Uses musl's C entrypoint (`#![no_main]`) so
//! musl reads `AT_SYSINFO_EHDR` and resolves `__kernel_clock_gettime` (arm64) or
//! `__vdso_clock_gettime` (x86-64) itself.
//!
//! - `vdso_clock libc <n>` / `vdso_clock syscall <n>`: `n` reads through musl's
//!   `clock_gettime` or the raw syscall, then prints
//!   `ok calls=<n> total_ns=<t> vdso=<0|1> first_ns=<ns> last_ns=<ns>` (exit 0), or
//!   `backward` (exit 3).
//! - `vdso_clock watch <ms>`: prints `ready`, reads through musl until its own
//!   clock has advanced `ms` milliseconds, then prints
//!   `ok reads=<n> max_gap_ns=<g> clone_gen=<c> sys_before=<ns> fast=<ns> sys_after=<ns>`
//!   (exit 0), or `backward` (exit 3). `clone_gen` is the `vvar` page's clone
//!   generation; `fast` is one more musl read between two raw syscall reads.
//! - `vdso_clock fork <n>` / `vdso_clock thread <n>`: a forked child or a second
//!   thread does the `libc <n>` run (its `ok` line), around which the parent prints
//!   `parent before_ns=<ns> after_ns=<ns>` from its own musl reads (exit 0).
//! - `vdso_clock nap <ms>`: prints `ready`, spins on its clock for 500 ms, waits `ms`
//!   milliseconds each in `nanosleep`, an empty `poll` and an empty `epoll_wait`, then
//!   prints `ok slept_ns=<ns> poll_ns=<ns> epoll_ns=<ns>` as its clock saw them.

#![no_main]

use std::ffi::{CStr, c_char, c_int, c_long, c_void};
use std::fmt::Write as _;

const CLOCK_MONOTONIC: c_int = 1;
const AT_SYSINFO_EHDR: u64 = 33;
#[cfg(target_arch = "aarch64")]
const SYS_CLOCK_GETTIME: c_long = 113;
#[cfg(target_arch = "x86_64")]
const SYS_CLOCK_GETTIME: c_long = 228;

#[repr(C)]
struct Timespec {
    sec: i64,
    nsec: i64,
}

unsafe extern "C" {
    fn clock_gettime(clk: c_int, ts: *mut Timespec) -> c_int;
    fn syscall(nr: c_long, ...) -> c_long;
    fn getauxval(kind: u64) -> u64;
    fn nanosleep(req: *const Timespec, rem: *mut Timespec) -> c_int;
    fn poll(fds: *mut c_void, nfds: u64, timeout: c_int) -> c_int;
    fn epoll_create1(flags: c_int) -> c_int;
    fn epoll_wait(ep: c_int, events: *mut c_void, max: c_int, timeout: c_int) -> c_int;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn fork() -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn _exit(code: c_int) -> !;
    fn pthread_create(
        t: *mut usize,
        attr: *const c_void,
        f: extern "C" fn(*mut c_void) -> *mut c_void,
        arg: *mut c_void,
    ) -> c_int;
    fn pthread_join(t: usize, ret: *mut *mut c_void) -> c_int;
}

/// Clone generation in the `vvar` page, which sits one page below the vDSO image.
fn vvar_clone_generation() -> u64 {
    let ehdr = unsafe { getauxval(AT_SYSINFO_EHDR) };
    if ehdr == 0 {
        return u64::MAX;
    }
    unsafe { ((ehdr - 4096 + 0x30) as *const u64).read_volatile() }
}

fn libc_now() -> u64 {
    let mut ts = Timespec { sec: 0, nsec: 0 };
    unsafe { clock_gettime(CLOCK_MONOTONIC, &mut ts) };
    ts.sec as u64 * 1_000_000_000 + ts.nsec as u64
}

fn syscall_now() -> u64 {
    let mut ts = Timespec { sec: 0, nsec: 0 };
    unsafe { syscall(SYS_CLOCK_GETTIME, CLOCK_MONOTONIC as c_long, &mut ts as *mut Timespec) };
    ts.sec as u64 * 1_000_000_000 + ts.nsec as u64
}

/// Stack-only line buffer so output costs exactly one `write` and no allocation.
struct Line {
    buf: [u8; 256],
    len: usize,
}

impl std::fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let end = self.len + s.len();
        if end > self.buf.len() {
            return Err(std::fmt::Error);
        }
        self.buf[self.len..end].copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

fn emit(args: std::fmt::Arguments<'_>) {
    let mut line = Line {
        buf: [0; 256],
        len: 0,
    };
    let _ = line.write_fmt(args);
    unsafe { write(1, line.buf.as_ptr().cast(), line.len) };
}

fn arg(argv: *const *const c_char, i: usize) -> &'static [u8] {
    unsafe { CStr::from_ptr(*argv.add(i)).to_bytes() }
}

fn timed(n: u64, read: fn() -> u64) -> c_int {
    let start = libc_now();
    let first = read();
    let mut prev = first;
    for _ in 1..n {
        let t = read();
        if t < prev {
            emit(format_args!("backward prev={prev} now={t}\n"));
            return 3;
        }
        prev = t;
    }
    let total = libc_now() - start;
    let vdso = (unsafe { getauxval(AT_SYSINFO_EHDR) } != 0) as u8;
    emit(format_args!(
        "ok calls={n} total_ns={total} vdso={vdso} first_ns={first} last_ns={prev}\n"
    ));
    0
}

fn watch(ms: u64) -> c_int {
    emit(format_args!("ready\n"));
    let mut prev = libc_now();
    let end = prev + ms * 1_000_000;
    let mut reads = 1u64;
    let mut max_gap = 0u64;
    while prev < end {
        let t = libc_now();
        if t < prev {
            emit(format_args!("backward prev={prev} now={t}\n"));
            return 3;
        }
        max_gap = max_gap.max(t - prev);
        prev = t;
        reads += 1;
    }
    let clone_gen = vvar_clone_generation();
    let (sys_before, fast, sys_after) = (syscall_now(), libc_now(), syscall_now());
    emit(format_args!(
        "ok reads={reads} max_gap_ns={max_gap} clone_gen={clone_gen} \
         sys_before={sys_before} fast={fast} sys_after={sys_after}\n"
    ));
    0
}

fn forked(n: u64) -> c_int {
    let before = libc_now();
    let pid = unsafe { fork() };
    if pid < 0 {
        return 4;
    }
    if pid == 0 {
        unsafe { _exit(timed(n, libc_now)) };
    }
    let mut status: c_int = -1;
    if unsafe { waitpid(pid, &mut status, 0) } != pid || status != 0 {
        return 5;
    }
    emit(format_args!(
        "parent before_ns={before} after_ns={}\n",
        libc_now()
    ));
    0
}

extern "C" fn thread_main(n: *mut c_void) -> *mut c_void {
    timed(n as u64, libc_now) as usize as *mut c_void
}

fn threaded(n: u64) -> c_int {
    let before = libc_now();
    let mut thread = 0usize;
    let mut code: *mut c_void = std::ptr::null_mut();
    if unsafe { pthread_create(&mut thread, std::ptr::null(), thread_main, n as *mut c_void) } != 0
        || unsafe { pthread_join(thread, &mut code) } != 0
    {
        return 4;
    }
    if !code.is_null() {
        return 5;
    }
    emit(format_args!(
        "parent before_ns={before} after_ns={}\n",
        libc_now()
    ));
    0
}

fn nap(ms: u64) -> c_int {
    emit(format_args!("ready\n"));
    let spin_end = libc_now() + 500_000_000;
    while libc_now() < spin_end {}
    let req = Timespec {
        sec: (ms / 1000) as i64,
        nsec: (ms % 1000 * 1_000_000) as i64,
    };
    let ep = unsafe { epoll_create1(0) };
    let mut ev = [0u8; 16];
    let t0 = libc_now();
    unsafe { nanosleep(&req, std::ptr::null_mut()) };
    let t1 = libc_now();
    unsafe { poll(std::ptr::null_mut(), 0, ms as c_int) };
    let t2 = libc_now();
    unsafe { epoll_wait(ep, ev.as_mut_ptr().cast(), 1, ms as c_int) };
    let t3 = libc_now();
    let (slept, polled, epolled) = (t1 - t0, t2 - t1, t3 - t2);
    emit(format_args!(
        "ok slept_ns={slept} poll_ns={polled} epoll_ns={epolled}\n"
    ));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn main(argc: c_int, argv: *const *const c_char) -> c_int {
    let mode = if argc > 1 { arg(argv, 1) } else { b"libc" };
    let n = if argc > 2 {
        std::str::from_utf8(arg(argv, 2))
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(10_000)
    } else {
        10_000
    };
    match mode {
        b"libc" => timed(n, libc_now),
        b"syscall" => timed(n, syscall_now),
        b"watch" => watch(n),
        b"fork" => forked(n),
        b"thread" => threaded(n),
        b"nap" => nap(n),
        _ => 2,
    }
}
