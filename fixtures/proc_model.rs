//! M2 process-model fixture: musl-static, one mode per `argv[1]`.
//!
//! Built by `cargo xtask fixtures` (`proc-model`) for both musl targets.
//! - `fork`: fork + waitpid, copy-on-write isolation, exit status, `ECHILD`.
//! - `vfork`: vfork + `_exit` + waitpid.
//! - `threads`: four pthreads bump a counter, joined through `CLONE_CHILD_CLEARTID` futex wakes.
//! - `exit-group`: `exit(5)` while a second thread spins in guest code.
//! - `spin`: two threads blocked in `futex`, a spinning child process, and `waitpid` (killed by the host).
//! - `exec`: fork, child execs `/bin/proc-model exec-target hello`, parent expects 42.
//! - `exec-threaded`: a thread blocks in `futex` while the main thread execs `exec-target`.
//! - `exec-race`: two threads call `execve` at once; exactly one image runs.
//! - `exec-script`: fork, child `execveat`s a `#!` script relative to a directory descriptor; its interpreter is `exec-target`.
//! - `exec-target`: prints `target <argv[2]> <envp[0]>` and exits 42.
//! - `rwx-fork` (x86-64): an RWX private page holding a libc-shaped `getpid` site is
//!   shared by `fork`, unshared when the child exits, made hot, then `uname` writes into
//!   the same page; the guest must read what the kernel wrote.
//! - `exec-hot` (x86-64): makes an R|X `getpid` site hot, then execs `exec-target`.

#![no_main]

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::atomic::{AtomicU32, Ordering};

unsafe extern "C" {
    fn fork() -> c_int;
    fn vfork() -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn _exit(code: c_int) -> !;
    fn exit(code: c_int) -> !;
    fn execve(path: *const c_char, argv: *const *const c_char, envp: *const *const c_char)
    -> c_int;
    fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn getpid() -> c_int;
    fn getppid() -> c_int;
    fn pthread_create(
        t: *mut usize,
        attr: *const c_void,
        f: extern "C" fn(*mut c_void) -> *mut c_void,
        arg: *mut c_void,
    ) -> c_int;
    fn pthread_join(t: usize, ret: *mut *mut c_void) -> c_int;
    fn syscall(n: i64, ...) -> i64;
}

#[cfg(target_arch = "x86_64")]
unsafe extern "C" {
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: i64,
    ) -> *mut c_void;
    fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
    fn uname(buf: *mut c_void) -> c_int;
}

#[cfg(target_arch = "x86_64")]
const SYS_FUTEX: i64 = 202;
#[cfg(target_arch = "aarch64")]
const SYS_FUTEX: i64 = 98;

#[cfg(target_arch = "x86_64")]
const SYS_EXECVEAT: i64 = 322;
#[cfg(target_arch = "aarch64")]
const SYS_EXECVEAT: i64 = 281;
const O_WRONLY_CREAT: c_int = 0o101;
const O_DIRECTORY: c_int = if cfg!(target_arch = "aarch64") {
    0o40000
} else {
    0o200000
};

static VALUE: AtomicU32 = AtomicU32::new(1);
static COUNTER: AtomicU32 = AtomicU32::new(0);

fn say(s: &[u8]) {
    unsafe { write(1, s.as_ptr().cast(), s.len()) };
}

fn wait_code(pid: c_int) -> c_int {
    let mut st: c_int = 0;
    if unsafe { waitpid(pid, &mut st, 0) } != pid || st & 0x7f != 0 {
        return -1;
    }
    (st >> 8) & 0xff
}

fn mode_fork() -> c_int {
    let parent = unsafe { getpid() };
    let pid = unsafe { fork() };
    if pid < 0 {
        return 10;
    }
    if pid == 0 {
        VALUE.store(2, Ordering::SeqCst);
        let code = if unsafe { getppid() } == parent { 7 } else { 9 };
        unsafe { _exit(code) };
    }
    if wait_code(pid) != 7 {
        return 11;
    }
    if VALUE.load(Ordering::SeqCst) != 1 {
        return 12;
    }
    let mut st: c_int = 0;
    if unsafe { waitpid(-1, &mut st, 0) } != -1 {
        return 13;
    }
    say(b"fork ok\n");
    0
}

#[inline(never)]
fn mode_vfork() -> c_int {
    let pid = unsafe { vfork() };
    if pid == 0 {
        unsafe { _exit(3) };
    }
    if pid < 0 || wait_code(pid) != 3 {
        return 20;
    }
    say(b"vfork ok\n");
    0
}

extern "C" fn bump(_: *mut c_void) -> *mut c_void {
    for _ in 0..1000 {
        COUNTER.fetch_add(1, Ordering::SeqCst);
    }
    std::ptr::null_mut()
}

extern "C" fn spin(_: *mut c_void) -> *mut c_void {
    loop {
        std::hint::spin_loop();
    }
}

fn mode_threads() -> c_int {
    let mut ts = [0usize; 4];
    for t in &mut ts {
        if unsafe { pthread_create(t, std::ptr::null(), bump, std::ptr::null_mut()) } != 0 {
            return 30;
        }
    }
    for t in ts {
        if unsafe { pthread_join(t, std::ptr::null_mut()) } != 0 {
            return 31;
        }
    }
    if COUNTER.load(Ordering::SeqCst) != 4000 {
        return 32;
    }
    say(b"threads ok\n");
    0
}

fn mode_exit_group() -> c_int {
    let mut t = 0usize;
    if unsafe { pthread_create(&mut t, std::ptr::null(), spin, std::ptr::null_mut()) } != 0 {
        return 40;
    }
    unsafe { exit(5) }
}

extern "C" fn block(_: *mut c_void) -> *mut c_void {
    let word = AtomicU32::new(0);
    loop {
        unsafe { syscall(SYS_FUTEX, word.as_ptr(), 0i64, 0i64, 0i64) };
    }
}

fn mode_spin() -> c_int {
    for _ in 0..2 {
        let mut t = 0usize;
        if unsafe { pthread_create(&mut t, std::ptr::null(), block, std::ptr::null_mut()) } != 0 {
            return 60;
        }
    }
    let pid = unsafe { fork() };
    if pid == 0 {
        spin(std::ptr::null_mut());
    }
    say(b"spinning\n");
    wait_code(pid)
}

fn exec_target() {
    let path = c"/bin/proc-model".as_ptr();
    let argv = [
        c"proc-model".as_ptr(),
        c"exec-target".as_ptr(),
        c"hello".as_ptr(),
        std::ptr::null(),
    ];
    let envp = [c"K=V".as_ptr(), std::ptr::null()];
    unsafe { execve(path, argv.as_ptr(), envp.as_ptr()) };
}

fn mode_exec() -> c_int {
    let pid = unsafe { fork() };
    if pid == 0 {
        exec_target();
        unsafe { _exit(50) };
    }
    if pid < 0 || wait_code(pid) != 42 {
        return 51;
    }
    say(b"exec ok\n");
    0
}

fn mode_exec_threaded() -> c_int {
    let mut t = 0usize;
    if unsafe { pthread_create(&mut t, std::ptr::null(), block, std::ptr::null_mut()) } != 0 {
        return 70;
    }
    exec_target();
    71
}

extern "C" fn exec_thread(_: *mut c_void) -> *mut c_void {
    exec_target();
    std::ptr::null_mut()
}

fn mode_exec_race() -> c_int {
    let mut t = 0usize;
    if unsafe { pthread_create(&mut t, std::ptr::null(), exec_thread, std::ptr::null_mut()) } != 0 {
        return 80;
    }
    exec_target();
    81
}

/// One private anonymous page with `mov $39,%eax; syscall; ret` at its start, `prot`.
#[cfg(target_arch = "x86_64")]
fn getpid_site_page(prot: c_int) -> Option<(*mut u8, extern "C" fn() -> c_int)> {
    const SITE: [u8; 8] = [0xb8, 39, 0, 0, 0, 0x0f, 0x05, 0xc3];
    let page = unsafe { mmap(std::ptr::null_mut(), 4096, 3, 0x22, -1, 0) };
    if page as isize == -1 {
        return None;
    }
    unsafe { std::ptr::copy_nonoverlapping(SITE.as_ptr(), page.cast(), SITE.len()) };
    if unsafe { mprotect(page, 4096, prot) } != 0 {
        return None;
    }
    Some((page.cast(), unsafe { std::mem::transmute(page) }))
}

#[cfg(target_arch = "x86_64")]
fn call_hot(site: extern "C" fn() -> c_int) -> bool {
    let me = unsafe { getpid() };
    (0..500).all(|_| site() == me)
}

#[cfg(target_arch = "x86_64")]
fn mode_rwx_fork() -> c_int {
    let Some((page, site)) = getpid_site_page(7) else {
        return 100;
    };
    let pid = unsafe { fork() };
    if pid == 0 {
        unsafe { _exit(0) };
    }
    if pid < 0 || wait_code(pid) != 0 {
        return 101;
    }
    if !call_hot(site) {
        return 102;
    }
    let buf = unsafe { page.add(2048) };
    if unsafe { uname(buf.cast()) } != 0 {
        return 103;
    }
    if unsafe { std::slice::from_raw_parts(buf, 6) } != b"Linux\0" {
        return 104;
    }
    say(b"rwx-fork ok\n");
    0
}

#[cfg(target_arch = "x86_64")]
fn mode_exec_hot() -> c_int {
    let Some((_, site)) = getpid_site_page(5) else {
        return 105;
    };
    if !call_hot(site) {
        return 106;
    }
    exec_target();
    107
}

fn mode_exec_script() -> c_int {
    let line = b"#!/bin/proc-model exec-target\n";
    let fd = unsafe { open(c"/bin/script".as_ptr(), O_WRONLY_CREAT, 0o755) };
    if fd < 0 || unsafe { write(fd, line.as_ptr().cast(), line.len()) } != line.len() as isize {
        return 90;
    }
    unsafe { close(fd) };
    let dir = unsafe { open(c"/bin".as_ptr(), O_DIRECTORY) };
    if dir != fd {
        return 91;
    }
    let pid = unsafe { fork() };
    if pid == 0 {
        let argv = [c"replaced".as_ptr(), c"ignored".as_ptr(), std::ptr::null()];
        let envp = [c"K=V".as_ptr(), std::ptr::null()];
        unsafe {
            syscall(
                SYS_EXECVEAT,
                dir,
                c"script".as_ptr(),
                argv.as_ptr(),
                envp.as_ptr(),
                0,
            )
        };
        unsafe { _exit(92) };
    }
    if pid < 0 || wait_code(pid) != 42 {
        return 93;
    }
    say(b"exec-script ok\n");
    0
}

fn mode_exec_target(argv: &[&[u8]], envp: *const *const c_char) -> c_int {
    let env0 = unsafe { CStr::from_ptr(*envp) }.to_bytes();
    say(b"target ");
    say(argv.get(2).copied().unwrap_or(b"?"));
    say(b" ");
    say(env0);
    say(b"\n");
    42
}

#[unsafe(no_mangle)]
pub extern "C" fn main(
    argc: c_int,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> c_int {
    let args: Vec<&[u8]> = (0..argc as usize)
        .map(|i| unsafe { CStr::from_ptr(*argv.add(i)) }.to_bytes())
        .collect();
    match args.get(1).copied() {
        Some(b"fork") => mode_fork(),
        Some(b"vfork") => mode_vfork(),
        Some(b"threads") => mode_threads(),
        Some(b"exit-group") => mode_exit_group(),
        Some(b"spin") => mode_spin(),
        Some(b"exec") => mode_exec(),
        Some(b"exec-threaded") => mode_exec_threaded(),
        Some(b"exec-race") => mode_exec_race(),
        Some(b"exec-script") => mode_exec_script(),
        Some(b"exec-target") => mode_exec_target(&args, envp),
        #[cfg(target_arch = "x86_64")]
        Some(b"rwx-fork") => mode_rwx_fork(),
        #[cfg(target_arch = "x86_64")]
        Some(b"exec-hot") => mode_exec_hot(),
        _ => 2,
    }
}
