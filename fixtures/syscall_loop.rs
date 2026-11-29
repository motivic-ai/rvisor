//! Syscall round-trip fixture: musl-static, `syscall-loop <n>` makes `n`
//! `getppid` calls and prints `ns <total nanoseconds>` measured with
//! `CLOCK_MONOTONIC` around the loop.

#![no_main]

use std::ffi::{CStr, c_char, c_int, c_long, c_void};

#[repr(C)]
struct Timespec {
    sec: i64,
    nsec: i64,
}

unsafe extern "C" {
    fn syscall(nr: c_long, ...) -> c_long;
    fn clock_gettime(clock: c_int, ts: *mut Timespec) -> c_int;
    fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
}

#[cfg(target_arch = "x86_64")]
const SYS_GETPPID: c_long = 110;
#[cfg(target_arch = "aarch64")]
const SYS_GETPPID: c_long = 173;

fn now() -> u64 {
    let mut ts = Timespec { sec: 0, nsec: 0 };
    unsafe { clock_gettime(1, &mut ts) };
    ts.sec as u64 * 1_000_000_000 + ts.nsec as u64
}

#[unsafe(no_mangle)]
pub extern "C" fn main(argc: c_int, argv: *const *const c_char) -> c_int {
    if argc < 2 {
        return 2;
    }
    let arg = unsafe { CStr::from_ptr(*argv.add(1)) };
    let Some(n) = arg.to_str().ok().and_then(|s| s.parse::<u64>().ok()) else {
        return 2;
    };
    let t0 = now();
    for _ in 0..n {
        unsafe { syscall(SYS_GETPPID) };
    }
    let line = format!("ns {}\n", now() - t0);
    unsafe { write(1, line.as_ptr().cast(), line.len()) };
    0
}
