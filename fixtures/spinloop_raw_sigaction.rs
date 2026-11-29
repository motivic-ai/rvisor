//! Gate G1 trampoline fixture: musl-static arm64 spinloop that installs its
//! SIGTERM handler via raw `rt_sigaction` (syscall 134) with NO `SA_RESTORER`.
//!
//! Built by `cargo xtask fixtures` for `aarch64-unknown-linux-musl`.
//! Because musl's libc `sigaction` always supplies `SA_RESTORER` on aarch64,
//! the standard `spinloop` fixture never exercises the kernel's signal-return
//! trampoline page. This variant bypasses libc `sigaction` and returns normally
//! from its handler so a missing Rule H2 trampoline page immediately crashes.
//!
//! Verified Linux arm64 syscall surface under `strace`:
//! `set_tid_address`, `rt_sigprocmask`, `rt_sigaction`, `write`, `rt_sigreturn`, `exit_group`.

#![no_main]

use std::ffi::{c_int, c_long};
use std::sync::atomic::{AtomicBool, Ordering};

const SYS_WRITE: c_long = 64;
const SYS_RT_SIGACTION: c_long = 134;
const STDOUT_FD: c_long = 1;
const SIGTERM: c_long = 15;
const SIGSET_SIZE: usize = 8;
const READY_LINE: &[u8] = b"ready\n";

static STOP: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn syscall(num: c_long, ...) -> c_long;
}

extern "C" fn handle_sigterm(_sig: c_int) {
    STOP.store(true, Ordering::Release);
}

#[unsafe(no_mangle)]
pub extern "C" fn main(_argc: c_int, _argv: *const *const u8) -> c_int {
    // Linux kernel `struct sigaction`:
    // [sa_handler, sa_flags (0 -> NO SA_RESTORER), sa_restorer (0), sa_mask (0)]
    let handler_addr = handle_sigterm as *const () as usize as u64;
    let kact: [u64; 4] = [handler_addr, 0, 0, 0];

    let rc = unsafe {
        syscall(
            SYS_RT_SIGACTION,
            SIGTERM,
            kact.as_ptr(),
            std::ptr::null_mut::<u64>(),
            SIGSET_SIZE,
        )
    };
    if rc != 0 {
        return 2;
    }

    // Emit a deterministic readiness marker once raw rt_sigaction succeeds
    // so harnesses never race SIGTERM against handler installation.
    let mut written = 0usize;
    while written < READY_LINE.len() {
        let n = unsafe {
            syscall(
                SYS_WRITE,
                STDOUT_FD,
                READY_LINE[written..].as_ptr(),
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
