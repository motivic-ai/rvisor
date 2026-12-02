//! Guest binary for `crates/rvisor-warden/tests/ready_from_guest.rs`.
//!
//! Subcommands (`argv[1]`):
//! - `wait-then-ready`: prints `waiting\n`, reads a line from stdin, writes `1\n` to
//!   `/run/rvisor/ready`, prints `wrote-ready\n`, waits for another line/EOF on stdin, exits 0.
//! - `wait-only`: prints `waiting\n` and blocks reading stdin until terminated.
//! - `ready-immediately-then-wait`: writes `1\n` to `/run/rvisor/ready`, prints `wrote-ready\n`,
//!   and sleeps until terminated.
//! - `exit-zero`: exits 0 without writing `/run/rvisor/ready`.
//! - `exit-signal <signo>`: kills itself with `<signo>` without writing `/run/rvisor/ready`.

use std::fs;
use std::io::{self, BufRead, Write};
use std::process;
use std::thread;
use std::time::Duration;

unsafe extern "C" {
    fn getpid() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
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

            fs::write("/run/rvisor/ready", b"1\n").expect("write /run/rvisor/ready");
            println!("wrote-ready");
            io::stdout().flush().expect("flush wrote-ready");

            line.clear();
            let _ = lock.read_line(&mut line);
        }
        Some("wait-only") => {
            println!("waiting");
            io::stdout().flush().expect("flush waiting");
            let mut line = String::new();
            let _ = io::stdin().lock().read_line(&mut line);
        }
        Some("ready-immediately-then-wait") => {
            fs::write("/run/rvisor/ready", b"1\n").expect("write /run/rvisor/ready");
            println!("wrote-ready");
            io::stdout().flush().expect("flush wrote-ready");
            loop {
                thread::sleep(Duration::from_secs(60));
            }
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
        other => {
            eprintln!("unexpected subcommand: {other:?}");
            process::exit(64);
        }
    }
}
