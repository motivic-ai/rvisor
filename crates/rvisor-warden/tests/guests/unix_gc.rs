//! Queues a pipe's write end and both ends of a datagram socket pair on the pair itself,
//! closes every descriptor for them, and reports the pipe's end of file. The test pins
//! descriptor 42 and writes the byte the guest waits for through descriptor 43.

use std::ffi::c_void;

const AF_UNIX: i32 = 1;
const SOCK_DGRAM: i32 = 2;
const SOL_SOCKET: i32 = 1;
const SCM_RIGHTS: i32 = 1;
const EINTR: i32 = 4;

#[repr(C)]
struct Iovec {
    base: *const c_void,
    len: usize,
}

#[repr(C)]
struct Msghdr {
    name: *const c_void,
    namelen: u32,
    iov: *const Iovec,
    iovlen: usize,
    control: *const c_void,
    controllen: usize,
    flags: i32,
}

#[repr(C)]
struct Rights {
    len: usize,
    level: i32,
    kind: i32,
    fds: [i32; 3],
}

unsafe extern "C" {
    fn pipe(fds: *mut i32) -> i32;
    fn socketpair(domain: i32, kind: i32, protocol: i32, fds: *mut i32) -> i32;
    fn sendmsg(fd: i32, msg: *const Msghdr, flags: i32) -> isize;
    fn dup2(from: i32, to: i32) -> i32;
    fn close(fd: i32) -> i32;
    fn read(fd: i32, buf: *mut u8, len: usize) -> isize;
    fn write(fd: i32, buf: *const u8, len: usize) -> isize;
    fn __errno_location() -> *mut i32;
}

fn say(line: &str) {
    assert_eq!(
        unsafe { write(1, line.as_ptr(), line.len()) },
        line.len() as isize
    );
}

fn main() {
    let (mut p, mut s) = ([0i32; 2], [0i32; 2]);
    let mut byte = 0u8;
    unsafe {
        assert_eq!(pipe(p.as_mut_ptr()), 0);
        assert_eq!(socketpair(AF_UNIX, SOCK_DGRAM, 0, s.as_mut_ptr()), 0);
        let rights = Rights {
            len: 16 + 12,
            level: SOL_SOCKET,
            kind: SCM_RIGHTS,
            fds: [p[1], s[0], s[1]],
        };
        let iov = Iovec {
            base: b"x".as_ptr().cast(),
            len: 1,
        };
        let msg = Msghdr {
            name: std::ptr::null(),
            namelen: 0,
            iov: &iov,
            iovlen: 1,
            control: (&raw const rights).cast(),
            controllen: size_of::<Rights>(),
            flags: 0,
        };
        assert_eq!(sendmsg(s[0], &msg, 0), 1);
        assert_eq!(close(s[0]), 0);

        assert!(dup2(p[1], 43) == 43 && close(p[1]) == 0);
        assert!(dup2(s[1], 42) == 42 && close(s[1]) == 0);
        assert!(read(p[0], &mut byte, 1) == 1 && byte == b'x');
        assert!(close(43) == 0 && close(42) == 0);
    }
    say("queued\n");
    let n = loop {
        let n = unsafe { read(p[0], &mut byte, 1) };
        if n >= 0 || unsafe { *__errno_location() } != EINTR {
            break n;
        }
    };
    assert_eq!(n, 0);
    say("pipe EOF\n");
}
