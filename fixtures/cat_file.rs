//! M2 rootfs fixture: musl-static `cat` that copies each `argv[1..]` file to stdout; with a
//! leading `--mmap` it reads each file through a private read-only mapping instead.
//!
//! Exit codes: `0` ok, `3` open failed, `4` read failed, `5` write failed, `6` mmap failed.
//! Syscall surface: startup (`arch_prctl` on x86-64, `set_tid_address`), `open`/`openat`,
//! `read`, `write`, `close`, `exit_group`; with `--mmap` also `lseek`, `mmap`, `munmap`.

#![no_main]

use std::ffi::{CStr, c_char, c_int, c_void};

unsafe extern "C" {
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    fn lseek(fd: c_int, offset: i64, whence: c_int) -> i64;
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: i64,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> c_int;
}

const SEEK_END: c_int = 2;
const PROT_READ: c_int = 1;
const MAP_PRIVATE: c_int = 2;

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
    let use_mmap = argc > 1 && unsafe { CStr::from_ptr(*argv.add(1)) } == c"--mmap";
    for i in 1 + use_mmap as usize..argc as usize {
        let fd = unsafe { open(*argv.add(i), 0) };
        if fd < 0 {
            return 3;
        }
        if use_mmap {
            let len = unsafe { lseek(fd, 0, SEEK_END) } as usize;
            let map = unsafe { mmap(std::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0) };
            unsafe { close(fd) };
            if map as isize == -1 {
                return 6;
            }
            if !write_all(unsafe { std::slice::from_raw_parts(map.cast(), len) }) {
                return 5;
            }
            unsafe { munmap(map, len) };
            continue;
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
