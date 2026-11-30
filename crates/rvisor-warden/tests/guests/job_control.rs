//! musl-static guest for `console_tty.rs`: job-control stops of a two-thread
//! process. `stopcont`: a child runs two threads counting in shared memory; 20
//! times the parent sends `SIGSTOP`, waits for `WUNTRACED`, checks both counters
//! are frozen, sends `SIGCONT`, waits for `WCONTINUED` and checks both move.
//! Exits 0, or 10+ on the first failure. `ticker`: a second thread prints
//! `tick<n>` every 100 ms while the main thread sits in `pause`.

use std::ffi::{c_int, c_long, c_void};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

unsafe extern "C" {
    fn fork() -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: c_long)
    -> *mut c_void;
    fn pause() -> c_int;
}

const SIGKILL: c_int = 9;
const SIGCONT: c_int = 18;
const SIGSTOP: c_int = 19;
const WUNTRACED: c_int = 2;
const WCONTINUED: c_int = 8;

fn fail(code: i32, what: &str) -> ! {
    println!("FAIL {what}");
    std::process::exit(code);
}

fn stopcont() {
    let shared = unsafe { mmap(std::ptr::null_mut(), 4096, 3, 0x21, -1, 0) };
    if shared as isize == -1 {
        fail(10, "mmap");
    }
    let counters: &'static [AtomicU64; 2] = unsafe { &*(shared as *const [AtomicU64; 2]) };
    let pid = unsafe { fork() };
    if pid == 0 {
        std::thread::spawn(move || {
            loop {
                counters[1].fetch_add(1, Ordering::Relaxed);
            }
        });
        loop {
            counters[0].fetch_add(1, Ordering::Relaxed);
        }
    }
    let read = || [0, 1].map(|i| counters[i].load(Ordering::Relaxed));
    let pause = || std::thread::sleep(Duration::from_millis(100));
    pause();
    for iter in 0..20 {
        let mut st = 0;
        unsafe { kill(pid, SIGSTOP) };
        if unsafe { waitpid(pid, &mut st, WUNTRACED) } != pid || st & 0xff != 0x7f {
            fail(11, &format!("iter {iter}: WUNTRACED status {st:#x}"));
        }
        let a = read();
        pause();
        let b = read();
        if a != b {
            fail(12, &format!("iter {iter}: still counting while stopped {a:?} -> {b:?}"));
        }
        unsafe { kill(pid, SIGCONT) };
        if unsafe { waitpid(pid, &mut st, WCONTINUED) } != pid || st != 0xffff {
            fail(13, &format!("iter {iter}: WCONTINUED status {st:#x}"));
        }
        pause();
        let c = read();
        if c[0] == b[0] || c[1] == b[1] {
            fail(14, &format!("iter {iter}: not counting after SIGCONT {b:?} -> {c:?}"));
        }
        println!("iter {iter} ok");
    }
    unsafe {
        kill(pid, SIGKILL);
        waitpid(pid, std::ptr::null_mut(), 0);
    }
    println!("stopcont done");
}

fn ticker() {
    std::thread::spawn(|| {
        for n in 0.. {
            println!("tick{n}");
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    loop {
        unsafe { pause() };
    }
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("stopcont") => stopcont(),
        Some("ticker") => ticker(),
        _ => fail(2, "usage: job_control stopcont|ticker"),
    }
}
