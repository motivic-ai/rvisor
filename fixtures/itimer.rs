//! Interval-timer fixture: musl-static, one mode per `argv[1]`, exit code 0 and
//! `<mode> ok` on success.
//!
//! - `pause`: one-shot `ITIMER_REAL` interrupts `pause` (`EINTR`), then reads as disarmed.
//! - `spin`: `ITIMER_REAL` reaches a thread that never leaves guest code.
//! - `interval`: a periodic `ITIMER_REAL` fires repeatedly and reports its interval.
//! - `cpu`: `ITIMER_VIRTUAL` and `ITIMER_PROF` stand still while the process sleeps and fire while it spins.
//! - `restart`: `SA_RESTART` restarts a blocked `read`; without it the `read` fails with `EINTR`.
//! - `exec`: a fork child starts with no timer; a timer armed before `execve` kills the new image.
//! - `exec-target`: checks the inherited timer is armed and waits for it.

#![no_main]

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Timeval {
    sec: i64,
    usec: i64,
}

#[repr(C)]
struct Timespec {
    sec: i64,
    nsec: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Itimerval {
    interval: Timeval,
    value: Timeval,
}

#[repr(C)]
struct Sigaction {
    handler: extern "C" fn(c_int),
    mask: [u64; 16],
    flags: c_int,
    restorer: usize,
}

unsafe extern "C" {
    fn setitimer(which: c_int, new: *const Itimerval, old: *mut Itimerval) -> c_int;
    fn getitimer(which: c_int, cur: *mut Itimerval) -> c_int;
    fn sigaction(sig: c_int, act: *const Sigaction, old: *mut Sigaction) -> c_int;
    fn pause() -> c_int;
    fn nanosleep(req: *const Timespec, rem: *mut Timespec) -> c_int;
    fn pipe(fds: *mut c_int) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, arg: c_int) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
    fn fork() -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn execve(path: *const c_char, argv: *const *const c_char, envp: *const *const c_char)
    -> c_int;
    fn _exit(code: c_int) -> !;
    fn __errno_location() -> *mut c_int;
}

const ITIMER_REAL: c_int = 0;
const ITIMER_VIRTUAL: c_int = 1;
const ITIMER_PROF: c_int = 2;
const SIGALRM: c_int = 14;
const SIGVTALRM: c_int = 26;
const SIGPROF: c_int = 27;
const SA_RESTART: c_int = 0x1000_0000;
const EINTR: c_int = 4;
const F_DUPFD: c_int = 0;
const MS: i64 = 1000;

static FIRED: AtomicU32 = AtomicU32::new(0);
static PIPE_W: AtomicI32 = AtomicI32::new(-1);

fn say(s: &[u8]) {
    unsafe { write(1, s.as_ptr().cast(), s.len()) };
}

fn errno() -> c_int {
    unsafe { *__errno_location() }
}

extern "C" fn on_signal(_: c_int) {
    FIRED.fetch_add(1, Ordering::SeqCst);
    let w = PIPE_W.load(Ordering::SeqCst);
    if w >= 0 {
        unsafe { write(w, b"x".as_ptr().cast(), 1) };
    }
}

fn handle(sig: c_int, flags: c_int) {
    let act = Sigaction {
        handler: on_signal,
        mask: [0; 16],
        flags,
        restorer: 0,
    };
    if unsafe { sigaction(sig, &act, std::ptr::null_mut()) } != 0 {
        unsafe { _exit(99) };
    }
}

fn arm(which: c_int, value_usec: i64, interval_usec: i64) -> Itimerval {
    let split = |usec: i64| Timeval {
        sec: usec / 1_000_000,
        usec: usec % 1_000_000,
    };
    let new = Itimerval {
        interval: split(interval_usec),
        value: split(value_usec),
    };
    let mut old = Itimerval::default();
    if unsafe { setitimer(which, &new, &mut old) } != 0 {
        unsafe { _exit(98) };
    }
    old
}

fn left(which: c_int) -> Itimerval {
    let mut cur = Itimerval::default();
    if unsafe { getitimer(which, &mut cur) } != 0 {
        unsafe { _exit(97) };
    }
    cur
}

fn usec(t: Timeval) -> i64 {
    t.sec * 1_000_000 + t.usec
}

fn spin_until_fired(n: u32) {
    while FIRED.load(Ordering::SeqCst) < n {
        std::hint::spin_loop();
    }
}

fn mode_pause() -> c_int {
    handle(SIGALRM, 0);
    arm(ITIMER_REAL, 30 * MS, 0);
    let cur = usec(left(ITIMER_REAL).value);
    if cur <= 0 || cur > 30 * MS {
        return 10;
    }
    if unsafe { pause() } != -1 || errno() != EINTR {
        return 11;
    }
    if FIRED.load(Ordering::SeqCst) != 1 {
        return 12;
    }
    let after = left(ITIMER_REAL);
    if usec(after.value) != 0 || usec(after.interval) != 0 {
        return 13;
    }
    say(b"pause ok\n");
    0
}

fn mode_spin() -> c_int {
    handle(SIGALRM, 0);
    arm(ITIMER_REAL, 30 * MS, 0);
    spin_until_fired(1);
    say(b"spin ok\n");
    0
}

fn mode_interval() -> c_int {
    handle(SIGALRM, 0);
    arm(ITIMER_REAL, 10 * MS, 10 * MS);
    while FIRED.load(Ordering::SeqCst) < 5 {
        unsafe { pause() };
    }
    let cur = left(ITIMER_REAL);
    if usec(cur.interval) != 10 * MS || usec(cur.value) <= 0 || usec(cur.value) > 10 * MS {
        return 20;
    }
    let old = arm(ITIMER_REAL, 0, 0);
    if usec(old.interval) != 10 * MS {
        return 21;
    }
    if usec(left(ITIMER_REAL).value) != 0 {
        return 22;
    }
    say(b"interval ok\n");
    0
}

fn mode_cpu() -> c_int {
    for (which, sig) in [(ITIMER_VIRTUAL, SIGVTALRM), (ITIMER_PROF, SIGPROF)] {
        FIRED.store(0, Ordering::SeqCst);
        handle(sig, 0);
        arm(which, 20 * MS, 0);
        let nap = Timespec {
            sec: 0,
            nsec: 150_000_000,
        };
        if unsafe { nanosleep(&nap, std::ptr::null_mut()) } != 0 {
            return 30;
        }
        if FIRED.load(Ordering::SeqCst) != 0 {
            return 31;
        }
        spin_until_fired(1);
        if usec(left(which).value) != 0 {
            return 32;
        }
    }
    say(b"cpu ok\n");
    0
}

fn mode_restart() -> c_int {
    let mut fds = [0 as c_int; 2];
    if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
        return 40;
    }
    // Keep clear of stdout when the sandbox starts without stdio descriptors.
    for fd in &mut fds {
        let high = unsafe { fcntl(*fd, F_DUPFD, 10) };
        unsafe { close(*fd) };
        *fd = high;
    }
    let mut byte = 0u8;

    handle(SIGALRM, SA_RESTART);
    PIPE_W.store(fds[1], Ordering::SeqCst);
    arm(ITIMER_REAL, 30 * MS, 0);
    if unsafe { read(fds[0], (&raw mut byte).cast(), 1) } != 1 || byte != b'x' {
        return 41;
    }

    handle(SIGALRM, 0);
    PIPE_W.store(-1, Ordering::SeqCst);
    arm(ITIMER_REAL, 30 * MS, 0);
    if unsafe { read(fds[0], (&raw mut byte).cast(), 1) } != -1 || errno() != EINTR {
        return 42;
    }
    if FIRED.load(Ordering::SeqCst) != 2 {
        return 43;
    }
    say(b"restart ok\n");
    0
}

fn mode_exec() -> c_int {
    arm(ITIMER_REAL, 60_000 * MS, 0);
    let pid = unsafe { fork() };
    if pid == 0 {
        if usec(left(ITIMER_REAL).value) != 0 {
            unsafe { _exit(50) };
        }
        arm(ITIMER_REAL, 200 * MS, 0);
        let path = c"/bin/itimer".as_ptr();
        let argv = [c"itimer".as_ptr(), c"exec-target".as_ptr(), std::ptr::null()];
        let envp = [std::ptr::null()];
        unsafe { execve(path, argv.as_ptr(), envp.as_ptr()) };
        unsafe { _exit(51) };
    }
    let mut st: c_int = 0;
    if pid < 0 || unsafe { waitpid(pid, &mut st, 0) } != pid {
        return 52;
    }
    if st & 0x7f != SIGALRM {
        return 53;
    }
    if usec(arm(ITIMER_REAL, 0, 0).value) <= 0 {
        return 54;
    }
    say(b"exec ok\n");
    0
}

fn mode_exec_target() -> c_int {
    let cur = usec(left(ITIMER_REAL).value);
    if cur <= 0 || cur > 200 * MS {
        return 60;
    }
    loop {
        unsafe { pause() };
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn main(argc: c_int, argv: *const *const c_char) -> c_int {
    let args: Vec<&[u8]> = (0..argc as usize)
        .map(|i| unsafe { CStr::from_ptr(*argv.add(i)) }.to_bytes())
        .collect();
    match args.get(1).copied() {
        Some(b"pause") => mode_pause(),
        Some(b"spin") => mode_spin(),
        Some(b"interval") => mode_interval(),
        Some(b"cpu") => mode_cpu(),
        Some(b"restart") => mode_restart(),
        Some(b"exec") => mode_exec(),
        Some(b"exec-target") => mode_exec_target(),
        _ => 2,
    }
}
