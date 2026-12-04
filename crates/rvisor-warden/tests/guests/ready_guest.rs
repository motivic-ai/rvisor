//! Guest binary for `crates/rvisor-warden/tests/guest_ready.rs`.
//!
//! Subcommands (`argv[1]`):
//! - `wait-then-ready`: prints `waiting\n`, reads a line, writes `1\n` to `/run/rvisor/ready`
//!   twice, prints `wrote-ready\n`, waits for another line/EOF, exits 0.
//! - `two-step-wait`: prints `waiting-1\n`, reads a line, prints `alive-after-restore\n`,
//!   reads a second line, writes `1\n` to `/run/rvisor/ready`, prints `wrote-ready\n`,
//!   waits for another line/EOF, exits 0.
//! - `exit-zero`: exits 0 without writing `/run/rvisor/ready`.
//! - `exit-signal <signo>`: kills itself with `<signo>` without writing `/run/rvisor/ready`.
//! - `ready-then-exit`: writes `1\n` to `/run/rvisor/ready` and immediately exits 0.
//! - `ready-immediately-then-wait`: writes `1\n` to `/run/rvisor/ready`, prints `wrote-ready\n`,
//!   and sleeps until terminated.
//! - `sigterm-writes-ready`: installs a `SIGTERM` handler that writes `1\n` to `/run/rvisor/ready`,
//!   prints `handler-installed\n`, waits for `SIGTERM`, prints `sigterm-wrote-ready\n`, exits 0.

use std::ffi::{c_char, c_int, c_void};
use std::fs;
use std::io::{self, BufRead, Write};
use std::process;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::thread;
use std::time::Duration;

const SIGTERM: c_int = 15;
const O_WRONLY: c_int = 1;

static GOT_SIGTERM: AtomicBool = AtomicBool::new(false);
static SIGTERM_WRITE_RC: AtomicI32 = AtomicI32::new(-1);

unsafe extern "C" {
    fn getpid() -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn signal(sig: c_int, handler: usize) -> usize;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
}

extern "C" fn on_sigterm(_sig: c_int) {
    let path = b"/run/rvisor/ready\0";
    let fd = unsafe { open(path.as_ptr().cast::<c_char>(), O_WRONLY, 0u32) };
    if fd >= 0 {
        let rc = unsafe { write(fd, b"1\n".as_ptr().cast::<c_void>(), 2) };
        unsafe { close(fd) };
        SIGTERM_WRITE_RC.store(rc as i32, Ordering::Release);
    }
    GOT_SIGTERM.store(true, Ordering::Release);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("wait-then-ready") => {
            println!("waiting");
            io::stdout().flush().expect("flush waiting");

            let stdin = io::stdin();
            let mut lock = stdin.lock();
            let mut line = String::new();
            lock.read_line(&mut line).expect("read release line");

            fs::write("/run/rvisor/ready", b"1\n").expect("first write /run/rvisor/ready");
            fs::write("/run/rvisor/ready", b"1\n").expect("second write /run/rvisor/ready");
            println!("wrote-ready");
            io::stdout().flush().expect("flush wrote-ready");

            line.clear();
            let _ = lock.read_line(&mut line);
        }
        Some("two-step-wait") => {
            println!("waiting-1");
            io::stdout().flush().expect("flush waiting-1");

            let stdin = io::stdin();
            let mut lock = stdin.lock();
            let mut line = String::new();
            lock.read_line(&mut line).expect("read post-restore ping");

            println!("alive-after-restore");
            io::stdout().flush().expect("flush alive-after-restore");

            line.clear();
            lock.read_line(&mut line).expect("read ready release line");

            fs::write("/run/rvisor/ready", b"1\n").expect("write /run/rvisor/ready");
            println!("wrote-ready");
            io::stdout().flush().expect("flush wrote-ready");

            line.clear();
            let _ = lock.read_line(&mut line);
        }
        Some("exit-zero") => {
            process::exit(0);
        }
        Some("exit-signal") => {
            let signo: i32 = args
                .get(2)
                .expect("exit-signal requires <signo>")
                .parse()
                .expect("parse signo");
            let rc = unsafe { kill(getpid(), signo) };
            assert_eq!(rc, 0, "kill self failed");
            loop {
                thread::sleep(Duration::from_secs(1));
            }
        }
        Some("ready-then-exit") => {
            fs::write("/run/rvisor/ready", b"1\n").expect("write /run/rvisor/ready");
            process::exit(0);
        }
        Some("ready-immediately-then-wait") => {
            fs::write("/run/rvisor/ready", b"1\n").expect("write /run/rvisor/ready");
            println!("wrote-ready");
            io::stdout().flush().expect("flush wrote-ready");
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        Some("sigterm-writes-ready") => {
            unsafe { signal(SIGTERM, on_sigterm as *const () as usize) };
            println!("handler-installed");
            io::stdout().flush().expect("flush handler-installed");
            while !GOT_SIGTERM.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(5));
            }
            let rc = SIGTERM_WRITE_RC.load(Ordering::Acquire);
            assert_eq!(
                rc, 2,
                "write /run/rvisor/ready inside SIGTERM handler failed: {rc}"
            );
            println!("sigterm-wrote-ready");
            io::stdout().flush().expect("flush sigterm-wrote-ready");
        }
        other => {
            eprintln!("unexpected subcommand: {other:?}");
            process::exit(64);
        }
    }
}
