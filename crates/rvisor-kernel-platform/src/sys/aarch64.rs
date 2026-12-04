//! Raw Linux syscall primitives for `aarch64` (`svc #0`).
//!
//! Zero external crate dependencies; safe to invoke in async-signal-safe
//! post-`clone` contexts without touching libc or allocator locks.

use core::arch::asm;

// Linux arm64 (`uapi/asm-generic/unistd.h`) syscall numbers.
pub const SYS_EVENTFD2: usize = 19;
pub const SYS_EPOLL_CREATE1: usize = 20;
pub const SYS_EPOLL_CTL: usize = 21;
pub const SYS_EPOLL_PWAIT: usize = 22;
pub const SYS_DUP3: usize = 24;
pub const SYS_FCNTL: usize = 25;
pub const SYS_IOCTL: usize = 29;
pub const SYS_FSTATFS: usize = 44;
pub const SYS_FTRUNCATE: usize = 46;
pub const SYS_FALLOCATE: usize = 47;
pub const SYS_OPENAT: usize = 56;
pub const SYS_CLOSE: usize = 57;
pub const SYS_LSEEK: usize = 62;
pub const SYS_READ: usize = 63;
pub const SYS_WRITE: usize = 64;
pub const SYS_PREAD64: usize = 67;
pub const SYS_PWRITE64: usize = 68;
pub const SYS_PPOLL: usize = 73;
pub const SYS_EXIT: usize = 93;
pub const SYS_EXIT_GROUP: usize = 94;
pub const SYS_FUTEX: usize = 98;
pub const SYS_CLOCK_GETTIME: usize = 113;
pub const SYS_PTRACE: usize = 117;
pub const SYS_SCHED_SETAFFINITY: usize = 122;
pub const SYS_SCHED_GETAFFINITY: usize = 123;
pub const SYS_KILL: usize = 129;
pub const SYS_TKILL: usize = 130;
pub const SYS_TGKILL: usize = 131;
pub const SYS_SIGALTSTACK: usize = 132;
pub const SYS_RT_SIGACTION: usize = 134;
pub const SYS_RT_SIGPROCMASK: usize = 135;
pub const SYS_RT_SIGTIMEDWAIT: usize = 137;
pub const SYS_RT_SIGRETURN: usize = 139;
pub const SYS_SETSID: usize = 157;
pub const SYS_PRCTL: usize = 167;
pub const SYS_GETPID: usize = 172;
pub const SYS_GETPPID: usize = 173;
pub const SYS_GETTID: usize = 178;
pub const SYS_SOCKETPAIR: usize = 199;
pub const SYS_SENDTO: usize = 206;
pub const SYS_RECVFROM: usize = 207;
pub const SYS_SENDMSG: usize = 211;
pub const SYS_RECVMSG: usize = 212;
pub const SYS_MUNMAP: usize = 215;
pub const SYS_MREMAP: usize = 216;
pub const SYS_CLONE: usize = 220;
pub const SYS_MMAP: usize = 222;
pub const SYS_MPROTECT: usize = 226;
pub const SYS_MADVISE: usize = 233;
pub const SYS_WAIT4: usize = 260;
pub const SYS_PRLIMIT64: usize = 261;
pub const SYS_SECCOMP: usize = 277;
pub const SYS_GETRANDOM: usize = 278;
pub const SYS_MEMFD_CREATE: usize = 279;
pub const SYS_USERFAULTFD: usize = 282;
pub const SYS_PIDFD_SEND_SIGNAL: usize = 424;
pub const SYS_PIDFD_OPEN: usize = 434;
pub const SYS_CLOSE_RANGE: usize = 436;
pub const SYS_CACHESTAT: usize = 451;

/// Raw 0-argument Linux syscall on `aarch64`.
///
/// # Safety
/// Caller must uphold the kernel ABI contract for syscall `nr`.
#[inline]
pub unsafe fn syscall0(nr: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "svc #0",
            inlateout("x8") nr => _,
            lateout("x0") ret,
            options(nostack),
        );
    }
    ret
}

/// Raw 1-argument Linux syscall on `aarch64`.
///
/// # Safety
/// Caller must uphold the kernel ABI contract for syscall `nr`.
#[inline]
pub unsafe fn syscall1(nr: usize, a0: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "svc #0",
            inlateout("x8") nr => _,
            inlateout("x0") a0 as isize => ret,
            options(nostack),
        );
    }
    ret
}

/// Raw 2-argument Linux syscall on `aarch64`.
///
/// # Safety
/// Caller must uphold the kernel ABI contract for syscall `nr`.
#[inline]
pub unsafe fn syscall2(nr: usize, a0: usize, a1: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "svc #0",
            inlateout("x8") nr => _,
            inlateout("x0") a0 as isize => ret,
            in("x1") a1,
            options(nostack),
        );
    }
    ret
}

/// Raw 3-argument Linux syscall on `aarch64`.
///
/// # Safety
/// Caller must uphold the kernel ABI contract for syscall `nr`.
#[inline]
pub unsafe fn syscall3(nr: usize, a0: usize, a1: usize, a2: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "svc #0",
            inlateout("x8") nr => _,
            inlateout("x0") a0 as isize => ret,
            in("x1") a1,
            in("x2") a2,
            options(nostack),
        );
    }
    ret
}

/// Raw 4-argument Linux syscall on `aarch64`.
///
/// # Safety
/// Caller must uphold the kernel ABI contract for syscall `nr`.
#[inline]
pub unsafe fn syscall4(nr: usize, a0: usize, a1: usize, a2: usize, a3: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "svc #0",
            inlateout("x8") nr => _,
            inlateout("x0") a0 as isize => ret,
            in("x1") a1,
            in("x2") a2,
            in("x3") a3,
            options(nostack),
        );
    }
    ret
}

/// Raw 6-argument Linux syscall on `aarch64`.
///
/// # Safety
/// Caller must uphold the kernel ABI contract for syscall `nr`.
#[inline]
pub unsafe fn syscall6(
    nr: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "svc #0",
            inlateout("x8") nr => _,
            inlateout("x0") a0 as isize => ret,
            in("x1") a1,
            in("x2") a2,
            in("x3") a3,
            in("x4") a4,
            in("x5") a5,
            options(nostack),
        );
    }
    ret
}
