//! Gate G1 fixture: musl-static spinloop that handles SIGTERM and exits 0.
//!
//! Built by `cargo xtask fixtures` for `aarch64-unknown-linux-musl` and
//! `x86_64-unknown-linux-musl`.
//! Uses `#![no_main]` with musl's C entrypoint so the binary links musl CRT
//! and `sigaction` (which sets `SA_RESTORER` and musl's own restorer stub)
//! without pulling in Rust's `std::rt` startup syscalls (`ppoll`, `sigaltstack`).
//!
//! Optional `argv[1]` modes (default behaviour with no args is unchanged):
//! - `--ready-node`: after installing the `SIGTERM` handler, write `1\n` to `/run/rvisor/ready`.
//! - `--exit-now`: exit 0 immediately without installing handlers or writing `/run/rvisor/ready`.
//!
//! Verified Linux arm64 syscall surface under `strace` (default mode):
//! `set_tid_address`, `rt_sigprocmask`, `rt_sigaction`, `write`, `rt_sigreturn`, `exit_group`.
//! Verified Linux x86-64 syscall surface under `strace` (default mode):
//! `arch_prctl`, `set_tid_address`, `rt_sigprocmask`, `rt_sigaction`, `write`, `rt_sigreturn`, `exit_group`.

#![no_main]

use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};

const STDOUT_FD: c_int = 1;
const SIGTERM: c_int = 15;
const O_WRONLY: c_int = 1;
const READY_LINE: &[u8] = b"ready\n";
const READY_NODE_PATH: &[u8] = b"/run/rvisor/ready\0";
const READY_NODE_PAYLOAD: &[u8] = b"1\n";

static STOP: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn sigaction(signum: c_int, act: *const u8, oldact: *mut u8) -> c_int;
    fn open(pathname: *const c_char, flags: c_int, ...) -> c_int;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
}

extern "C" fn handle_sigterm(_sig: c_int) {
    STOP.store(true, Ordering::Release);
}

unsafe fn cstr_eq(ptr: *const u8, expected: &[u8]) -> bool {
    if ptr.is_null() {
        return false;
    }
    let mut i = 0;
    while i < expected.len() {
        if unsafe { *ptr.add(i) } != expected[i] {
            return false;
        }
        i += 1;
    }
    unsafe { *ptr.add(i) == 0 }
}

#[unsafe(no_mangle)]
pub extern "C" fn main(argc: c_int, argv: *const *const u8) -> c_int {
    let mut write_ready_node = false;
    if argc >= 2 && !argv.is_null() {
        let arg1 = unsafe { *argv.add(1) };
        if unsafe { cstr_eq(arg1, b"--exit-now") } {
            return 0;
        }
        if unsafe { cstr_eq(arg1, b"--ready-node") } {
            write_ready_node = true;
        }
    }

    // musl aarch64 and x86-64 `struct sigaction` is 152 bytes:
    // sa_handler (8) + sa_flags (8) + sa_restorer (8) + sa_mask (128).
    let mut act = [0u8; 152];
    let handler_addr = handle_sigterm as *const () as usize;
    act[0..8].copy_from_slice(&handler_addr.to_ne_bytes());

    let rc = unsafe { sigaction(SIGTERM, act.as_ptr(), std::ptr::null_mut()) };
    if rc != 0 {
        return 2;
    }

    if write_ready_node {
        let fd = unsafe { open(READY_NODE_PATH.as_ptr().cast::<c_char>(), O_WRONLY) };
        if fd < 0 {
            return 3;
        }
        let n = unsafe {
            write(
                fd,
                READY_NODE_PAYLOAD.as_ptr().cast::<c_void>(),
                READY_NODE_PAYLOAD.len(),
            )
        };
        let _ = unsafe { close(fd) };
        if n != READY_NODE_PAYLOAD.len() as isize {
            return 4;
        }
    }

    // Emit a deterministic readiness marker once the SIGTERM handler is installed
    // so harnesses and tests never race SIGTERM against startup.
    let mut written = 0;
    while written < READY_LINE.len() {
        let n = unsafe {
            write(
                STDOUT_FD,
                READY_LINE[written..].as_ptr().cast::<c_void>(),
                READY_LINE.len() - written,
            )
        };
        if n <= 0 {
            break;
        }
        written += n as usize;
    }

    while !STOP.load(Ordering::Acquire) {
        std::hint::spin_loop();
    }

    0
}
