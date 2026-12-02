//! Guest fixture for `rvisor-warden` `--export-root` tests.
//!
//! Subcommands (`argv[1]`):
//! - `mutate`: creates a file in a new directory, partially overwrites a base file,
//!   removes a base file, creates a symlink, writes through `MAP_SHARED` without `msync`,
//!   and exits 0.
//! - `mutate2`: checks `/out/sub/created.txt` from step 1, writes `/out/step2.txt`, exits 0.
//! - `verify <path> <expected>`: exits 0 iff `<path>` has bytes equal to `<expected>`.
//! - `write <path> <content>`: writes `<content>` to `<path>` and exits 0.
//! - `mkdir <path>`: creates the directory `<path>` and exits 0.
//! - `mkdir-wait <path>`: creates the directory `<path>` and sleeps until killed.
//! - `noop`: reads `/etc/patchme` without mutating `/` and exits 0.
//! - `fail`: creates `/out_should_not_export` and exits 1.
//! - `check-env <KEY=VALUE>...`: verifies every `KEY=VALUE` matches the guest environment.
//! - `check-cwd <expected>`: verifies `getcwd` equals `<expected>` and prints it.
//! - `exit <code>`: exits with `<code>`.
//! - `signal <signo>`: kills itself with `<signo>`.
//! - `wait`: creates `/out/mid_run.txt`, prints `ready\n`, and sleeps until killed.

use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::symlink;
use std::process;
use std::thread;
use std::time::Duration;

unsafe extern "C" {
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
    fn getpid() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
}

const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("mutate") => {
            fs::create_dir_all("/out/sub").unwrap();
            fs::write("/out/sub/created.txt", b"created by guest\n").unwrap();

            let mut patch = OpenOptions::new().write(true).open("/etc/patchme").unwrap();
            patch.seek(SeekFrom::Start(6)).unwrap();
            patch.write_all(b"PATCHED").unwrap();
            drop(patch);

            fs::remove_file("/etc/doomed").unwrap();
            symlink("sub/created.txt", "/out/link").unwrap();

            let mapped = OpenOptions::new()
                .read(true)
                .write(true)
                .open("/data/mapped")
                .unwrap();
            let ptr = unsafe {
                mmap(
                    std::ptr::null_mut(),
                    8192,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    mapped.as_raw_fd(),
                    0,
                )
            };
            assert_ne!(ptr as isize, -1, "mmap MAP_SHARED failed");
            unsafe {
                for (i, &b) in b"MAP_SHARED_DIRTY".iter().enumerate() {
                    ptr.add(128 + i).write_volatile(b);
                }
                for (i, &b) in b"PAGE2_DIRTY".iter().enumerate() {
                    ptr.add(4096 + 16 + i).write_volatile(b);
                }
            }
            // Deliberately skip `msync` and exit while mapped.
        }
        Some("mutate2") => {
            let prev = fs::read("/out/sub/created.txt").expect("step 1 file must exist");
            assert_eq!(prev, b"created by guest\n");
            let base = fs::read("/etc/patchme").expect("patched base file must exist");
            assert_eq!(base, b"hello PATCHEDl tail\n");
            fs::write("/out/step2.txt", b"step2 on top of step1\n").unwrap();
        }
        Some("verify") => {
            let path = args.get(2).expect("verify requires <path>");
            let expected = args.get(3).expect("verify requires <expected>");
            let got = fs::read(path).unwrap_or_else(|e| {
                eprintln!("read {path}: {e}");
                process::exit(2);
            });
            if got != expected.as_bytes() {
                eprintln!(
                    "mismatch at {path}: got {:?}, expected {:?}",
                    String::from_utf8_lossy(&got),
                    expected
                );
                process::exit(3);
            }
        }
        Some("write") => {
            let path = args.get(2).expect("write requires <path>");
            let content = args.get(3).expect("write requires <content>");
            fs::write(path, content).unwrap();
        }
        Some(mode @ ("mkdir" | "mkdir-wait")) => {
            fs::create_dir(args.get(2).expect("mkdir requires <path>")).unwrap();
            while mode == "mkdir-wait" {
                thread::sleep(Duration::from_secs(1));
            }
        }
        Some("noop") => {
            let _ = fs::read("/etc/patchme").unwrap();
        }
        Some("fail") => {
            fs::write("/out_should_not_export", b"nope").unwrap();
            process::exit(1);
        }
        Some("check-env") => {
            for pair in &args[2..] {
                let (key, expected) = pair.split_once('=').expect("check-env expects KEY=VALUE");
                let got = std::env::var(key).unwrap_or_else(|_| {
                    eprintln!("missing env var {key}");
                    process::exit(4);
                });
                if got != expected {
                    eprintln!("env {key}: got {got:?}, expected {expected:?}");
                    process::exit(5);
                }
            }
        }
        Some("check-cwd") => {
            let expected = args.get(2).expect("check-cwd requires <expected>");
            let got = std::env::current_dir().expect("getcwd");
            let got_str = got.to_string_lossy();
            println!("{got_str}");
            let _ = std::io::stdout().flush();
            if got_str != *expected {
                eprintln!("cwd mismatch: got {got_str:?}, expected {expected:?}");
                process::exit(6);
            }
        }
        Some("exit") => {
            let code: i32 = args
                .get(2)
                .expect("exit requires <code>")
                .parse()
                .expect("parse exit code");
            process::exit(code);
        }
        Some("signal") => {
            let signo: i32 = args
                .get(2)
                .expect("signal requires <signo>")
                .parse()
                .expect("parse signo");
            let rc = unsafe { kill(getpid(), signo) };
            assert_eq!(rc, 0, "kill self failed");
            loop {
                thread::sleep(Duration::from_secs(1));
            }
        }
        Some("wait") => {
            fs::create_dir_all("/out").unwrap();
            fs::write("/out/mid_run.txt", b"in flight\n").unwrap();
            println!("ready");
            let _ = std::io::stdout().flush();
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        other => {
            eprintln!("unexpected subcommand: {other:?}");
            process::exit(64);
        }
    }
}
