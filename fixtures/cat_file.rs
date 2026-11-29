//! M2 rootfs fixture: musl-static `cat` that copies each `argv[1..]` file to stdout.
//!
//! Exit codes: `0` ok, `3` open failed, `4` read failed, `5` write failed.
//! Syscall surface: startup (`arch_prctl` on x86-64, `set_tid_address`), `open`/`openat`,
//! `read`, `write`, `close`, `exit_group`.

#![no_main]

use std::ffi::{c_char, c_int, c_void};

unsafe extern "C" {
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
}

fn write_all(mut buf: &[u8]) -> bool {
    while !buf.is_empty() {
        let n = unsafe { write(1, buf.as_ptr().cast(), buf.len()) };
        if n <= 0 {
            return false;
        }
        buf = &buf[n as usize..];
    }
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn main(argc: c_int, argv: *const *const c_char) -> c_int {
    let mut buf = [0u8; 4096];
    for i in 1..argc as usize {
        let fd = unsafe { open(*argv.add(i), 0) };
        if fd < 0 {
            return 3;
        }
        loop {
            let n = unsafe { read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                return 4;
            }
            if n == 0 {
                break;
            }
            if !write_all(&buf[..n as usize]) {
                return 5;
            }
        }
        unsafe { close(fd) };
    }
    0
}
