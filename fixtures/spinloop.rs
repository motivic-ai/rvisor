//! Gate G1 fixture: musl-static arm64 spinloop that handles SIGTERM and exits 0.
//!
//! Built by `cargo xtask fixtures` for `aarch64-unknown-linux-musl`.
//! Uses `#![no_main]` with musl's C entrypoint so the binary links musl CRT
//! and `sigaction` (which sets `SA_RESTORER` and musl's own restorer stub)
//! without pulling in Rust's `std::rt` startup syscalls (`ppoll`, `sigaltstack`).
//!
//! Verified Linux arm64 syscall surface under `strace`:
//! `set_tid_address`, `rt_sigprocmask`, `rt_sigaction`, `rt_sigreturn`, `exit_group`.

#![no_main]

use std::ffi::c_int;
use std::sync::atomic::{AtomicBool, Ordering};

const SIGTERM: c_int = 15;

static STOP: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn sigaction(signum: c_int, act: *const u8, oldact: *mut u8) -> c_int;
}

extern "C" fn handle_sigterm(_sig: c_int) {
    STOP.store(true, Ordering::Release);
}

#[unsafe(no_mangle)]
pub extern "C" fn main(_argc: c_int, _argv: *const *const u8) -> c_int {
    // musl aarch64 `struct sigaction` is 152 bytes:
    // sa_handler (8) + sa_flags (8) + sa_restorer (8) + sa_mask (128).
    let mut act = [0u8; 152];
    let handler_addr = handle_sigterm as *const () as usize;
    act[0..8].copy_from_slice(&handler_addr.to_ne_bytes());

    let rc = unsafe { sigaction(SIGTERM, act.as_ptr(), std::ptr::null_mut()) };
    if rc != 0 {
        return 2;
    }

    while !STOP.load(Ordering::Acquire) {
        std::hint::spin_loop();
    }

    0
}
