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
//! - `exec-target`: prints `target <argv[2]> <envp[0]>` and exits 42.
//! - `rwx-fork` (x86-64): a writable and executable private page with a hot syscall site is
//!   write-protected by fork; the kernel's write of a syscall result into it is then read back.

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
    #[cfg(target_arch = "x86_64")]
    fn mmap(
        a: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: i64,
    ) -> *mut c_void;
}

#[cfg(target_arch = "x86_64")]
const SYS_FUTEX: i64 = 202;
#[cfg(target_arch = "aarch64")]
const SYS_FUTEX: i64 = 98;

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

fn mode_exec_target(argv: &[&[u8]], envp: *const *const c_char) -> c_int {
    let env0 = unsafe { CStr::from_ptr(*envp) }.to_bytes();
    say(b"target ");
    say(argv.get(2).copied().unwrap_or(b"?"));
    say(b" ");
    say(env0);
    say(b"\n");
    42
}

#[cfg(target_arch = "x86_64")]
fn mode_rwx_fork() -> c_int {
    // PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS
    let p = unsafe { mmap(std::ptr::null_mut(), 4096, 7, 0x22, -1, 0) } as *mut u8;
    if p as isize == -1 {
        return 90;
    }
    // mov $39, %eax; syscall; ret (getpid, the shape libc wrappers have)
    let code = [0xb8u8, 39, 0, 0, 0, 0x0f, 0x05, 0xc3];
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), p, code.len()) };
    let call: extern "C" fn() -> i64 = unsafe { std::mem::transmute(p) };
    let buf = unsafe { p.add(0x800) };
    unsafe { buf.write_volatile(0x11) };
    let me = call();
    let pid = unsafe { fork() };
    if pid == 0 {
        unsafe { _exit(0) };
    }
    if pid < 0 || wait_code(pid) != 0 {
        return 91;
    }
    for _ in 0..500 {
        if call() != me {
            return 92;
        }
    }
    // uname(2): the kernel writes `sysname` at the start of the buffer.
    if unsafe { syscall(63, buf) } != 0 {
        return 93;
    }
    if unsafe { buf.read_volatile() } == 0x11 {
        say(b"rwx-fork stale\n");
        return 94;
    }
    say(b"rwx-fork ok\n");
    0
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
        Some(b"exec-target") => mode_exec_target(&args, envp),
        #[cfg(target_arch = "x86_64")]
        Some(b"rwx-fork") => mode_rwx_fork(),
        _ => 2,
    }
}
