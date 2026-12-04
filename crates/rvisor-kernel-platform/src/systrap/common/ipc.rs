//! Arch-neutral Linux kernel ABI structs and warden-side IPC / futex / pidfd /
//! socket / epoll / memfd helpers shared across systrap backends.

use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicU32, AtomicU64};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::time::{CLOCK_MONOTONIC, Timespec};
use rvisor_kernel_core::PlatformError;

use super::{
    AF_UNIX, EFD_CLOEXEC, EFD_NONBLOCK, EPOLL_CLOEXEC, EPOLL_CTL_ADD, EPOLL_CTL_DEL, FUTEX_WAIT,
    FUTEX_WAKE, MSG_CMSG_CLOEXEC, MSG_DONTWAIT, MSG_NOSIGNAL, SCM_RIGHTS, SOCK_CLOEXEC,
    SOCK_SEQPACKET, SOL_SOCKET,
};
use crate::host::OwnedFd;
use crate::sys;

// ---------------------------------------------------------------------------
// Kernel ABI structs
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(crate) struct SockFilter {
    pub(crate) code: u16,
    pub(crate) jt: u8,
    pub(crate) jf: u8,
    pub(crate) k: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(crate) struct SockFprog {
    pub(crate) len: u16,
    pub(crate) _pad: [u16; 3],
    pub(crate) filter: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(crate) struct SeccompData {
    pub(crate) nr: c_int,
    pub(crate) arch: u32,
    pub(crate) instruction_pointer: u64,
    pub(crate) args: [u64; 6],
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(crate) struct SeccompNotif {
    pub(crate) id: u64,
    pub(crate) pid: u32,
    pub(crate) flags: u32,
    pub(crate) data: SeccompData,
}

/// Linux `struct epoll_event`: 12 bytes packed on `x86_64`, 16 bytes aligned on `aarch64`.
#[cfg_attr(target_arch = "x86_64", repr(C, packed))]
#[cfg_attr(not(target_arch = "x86_64"), repr(C))]
#[derive(Copy, Clone, Default)]
pub(crate) struct EpollEvent {
    pub(crate) events: u32,
    pub(crate) data: u64,
}

#[repr(C)]
pub(crate) struct IoVec {
    pub(crate) iov_base: *mut c_void,
    pub(crate) iov_len: usize,
}

#[repr(C)]
pub(crate) struct MsgHdr {
    pub(crate) msg_name: *mut c_void,
    pub(crate) msg_namelen: u32,
    pub(crate) _pad0: u32,
    pub(crate) msg_iov: *mut IoVec,
    pub(crate) msg_iovlen: usize,
    pub(crate) msg_control: *mut c_void,
    pub(crate) msg_controllen: usize,
    pub(crate) msg_flags: c_int,
    pub(crate) _pad1: c_int,
}

#[repr(C, align(8))]
pub(crate) struct CmsgFdBuf {
    pub(crate) cmsg_len: usize,
    pub(crate) cmsg_level: c_int,
    pub(crate) cmsg_type: c_int,
    pub(crate) fd: c_int,
    pub(crate) _pad: c_int,
}

#[repr(C)]
pub(crate) struct RLimit {
    pub(crate) rlim_cur: u64,
    pub(crate) rlim_max: u64,
}

// ---------------------------------------------------------------------------
// Error decoding, raw atomic projection, & clock helpers
// ---------------------------------------------------------------------------

#[inline]
pub(crate) fn errno_to_platform_error(errno: i32) -> PlatformError {
    match errno {
        e if e == Errno::ENOMEM.raw() => PlatformError::OutOfMemory,
        e if e == Errno::EINVAL.raw() => PlatformError::InvalidArgument,
        other => PlatformError::Backend(other),
    }
}

/// Reinterpret a raw `*const AtomicU32` field pointer (obtained via `&raw const (*base).field`)
/// as `&AtomicU32` without ever constructing an intermediate `&Parent` reference.
///
/// # Safety
/// `p` must point to a valid, properly aligned `AtomicU32` that remains mapped for `'a`.
#[inline]
pub(crate) unsafe fn raw_atomic<'a>(p: *const AtomicU32) -> &'a AtomicU32 {
    // SAFETY: Caller guarantees validity, alignment, and lifetime `'a`.
    unsafe { &*p }
}

/// Reinterpret a raw `*const AtomicU64` field pointer as `&AtomicU64` without forming `&Parent`.
///
/// # Safety
/// `p` must point to a valid, properly aligned `AtomicU64` that remains mapped for `'a`.
#[inline]
pub(crate) unsafe fn raw_atomic_u64<'a>(p: *const AtomicU64) -> &'a AtomicU64 {
    // SAFETY: Caller guarantees validity, alignment, and lifetime `'a`.
    unsafe { &*p }
}

/// Safely decode a stub RPC return value without ever panicking on hostile values
/// (e.g. `i64::MIN` written by an untrusted guest into `shm.rpc_ret` or `shm.mm_ret`).
#[inline]
pub(crate) fn decode_rpc_i64(ret: i64) -> Result<u64, PlatformError> {
    if (-4095..0).contains(&ret) {
        Err(errno_to_platform_error((-ret) as i32))
    } else if ret < 0 {
        Err(PlatformError::Backend(Errno::EIO.raw()))
    } else {
        Ok(ret as u64)
    }
}

/// Safely decode `shm.stub_err` without panicking on hostile values (e.g. `i64::MIN`).
#[inline]
pub(crate) fn decode_stub_dead_error(code: i64) -> PlatformError {
    let errno = if (-4095..0).contains(&code) {
        (-code) as i32
    } else {
        Errno::EIO.raw()
    };
    errno_to_platform_error(errno)
}

#[inline]
pub(crate) fn ns_to_timespec(ns: u64) -> (i64, i64) {
    if ns == 0 {
        return (0, 0);
    }
    let sec = (ns / 1_000_000_000).min(i64::MAX as u64) as i64;
    let nsec = (ns % 1_000_000_000) as i64;
    (sec, nsec)
}

#[inline]
pub(crate) fn monotonic_nanos() -> u64 {
    let Ok(ts) = sys::clock_gettime(CLOCK_MONOTONIC) else {
        return 0;
    };
    if ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return 0;
    }
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

// ---------------------------------------------------------------------------
// memfd helpers
// ---------------------------------------------------------------------------

/// Allocate and size a `memfd` of `size` bytes with `flags`.
pub(crate) fn create_memfd(
    name_nul: &[u8],
    flags: usize,
    size: usize,
) -> Result<OwnedFd, PlatformError> {
    let raw_fd = sys::memfd_create(name_nul, flags).map_err(errno_to_platform_error)?;
    let fd = OwnedFd::new(raw_fd);
    loop {
        match sys::ftruncate(fd.as_raw_fd(), size as i64) {
            Ok(()) => break,
            Err(e) if e == Errno::EINTR.raw() => continue,
            Err(e) => return Err(errno_to_platform_error(e)),
        }
    }
    Ok(fd)
}

/// Re-open an existing memfd as `O_RDONLY | O_CLOEXEC` via `/proc/self/fd/<fd>`
/// so mapping it `MAP_SHARED | PROT_READ` in the stub clears `VM_MAYWRITE`.
/// Fails closed if `/proc/self/fd/<fd>` cannot be opened read-only.
pub(crate) fn open_readonly_memfd(fd: i32) -> Result<OwnedFd, PlatformError> {
    let path = format!("/proc/self/fd/{fd}\0");
    sys::openat(
        sys::AT_FDCWD,
        path.as_bytes(),
        sys::O_RDONLY | sys::O_CLOEXEC,
        0,
    )
    .map(OwnedFd::new)
    .map_err(errno_to_platform_error)
}

// ---------------------------------------------------------------------------
// Futex, pidfd, socketpair, SCM_RIGHTS, & epoll/eventfd helpers (warden side)
// ---------------------------------------------------------------------------

#[inline]
pub(crate) fn futex_wake_shared(word: &AtomicU32, count: u32) {
    // SAFETY: `word` is a 4-byte aligned live `AtomicU32` inside shared memory.
    unsafe {
        let _ = sys::syscall6(
            sys::SYS_FUTEX,
            core::ptr::from_ref(word) as usize,
            FUTEX_WAKE,
            count as usize,
            0,
            0,
            0,
        );
    }
}

/// Wait on shared `futex(FUTEX_WAIT)` with a bounded timeout so a dead stub can never hang forever.
#[inline]
pub(crate) fn futex_wait_timeout(word: &AtomicU32, expected: u32, timeout_ns: i64) -> i32 {
    let ts = Timespec {
        tv_sec: timeout_ns / 1_000_000_000,
        tv_nsec: timeout_ns % 1_000_000_000,
    };
    // SAFETY: `word` is a 4-byte aligned live `AtomicU32` and `ts` is a valid `Timespec`.
    match sys::decode_ret(unsafe {
        sys::syscall6(
            sys::SYS_FUTEX,
            core::ptr::from_ref(word) as usize,
            FUTEX_WAIT,
            expected as usize,
            (&raw const ts) as usize,
            0,
            0,
        )
    }) {
        Ok(_) => 0,
        Err(e) => e,
    }
}

pub(crate) fn try_pidfd_open(pid: i32) -> Option<OwnedFd> {
    // SAFETY: `pidfd_open(pid, 0)` takes integer arguments and sets `O_CLOEXEC` automatically.
    sys::decode_ret(unsafe { sys::syscall2(sys::SYS_PIDFD_OPEN, pid as isize as usize, 0) })
        .ok()
        .map(|fd| OwnedFd::new(fd as i32))
}

#[inline]
pub(crate) fn pidfd_send_signal(pidfd: i32, sig: i32) -> Result<(), i32> {
    // SAFETY: `pidfd_send_signal(pidfd, sig, NULL, 0)` validates the kernel process handle
    // so signals can never be delivered to a recycled PID.
    sys::decode_ret(unsafe {
        sys::syscall4(
            sys::SYS_PIDFD_SEND_SIGNAL,
            pidfd as isize as usize,
            sig as isize as usize,
            0,
            0,
        )
    })
    .map(|_| ())
}

/// Non-blocking: has the process behind `pidfd` exited (`POLLIN`)?
pub(crate) fn pidfd_exited(pidfd: &OwnedFd) -> bool {
    poll_in(pidfd.as_raw_fd(), 0)
}

/// Wait up to `timeout_ns` for `fd` to become readable, retrying on `EINTR`
/// (including non-blocking `timeout_ns == 0` probes, which retry with a zero timespec).
pub(crate) fn poll_in(fd: i32, timeout_ns: u64) -> bool {
    const POLLIN: i16 = 1;
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    let deadline = (timeout_ns > 0).then(|| monotonic_nanos().saturating_add(timeout_ns));
    loop {
        let rem = deadline.map_or(0, |d| d.saturating_sub(monotonic_nanos()));
        let mut pfd = PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        let ts = Timespec {
            tv_sec: (rem / 1_000_000_000) as _,
            tv_nsec: (rem % 1_000_000_000) as _,
        };
        // SAFETY: `pfd` and `ts` are valid for the duration of the call.
        match sys::decode_ret(unsafe {
            sys::syscall4(
                sys::SYS_PPOLL,
                (&raw mut pfd) as usize,
                1,
                (&raw const ts) as usize,
                0,
            )
        }) {
            Ok(n) => return n > 0 && (pfd.revents & POLLIN) != 0,
            Err(e) if e == Errno::EINTR.raw() => {
                if deadline.is_some_and(|d| monotonic_nanos() >= d) {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
}

/// Wait until every process in `pidfds` has exited, or until `deadline`.
pub(crate) fn wait_all_exited<'a>(pidfds: impl Iterator<Item = &'a OwnedFd>, deadline: u64) {
    for pidfd in pidfds {
        let rem = deadline.saturating_sub(monotonic_nanos());
        if !pidfd_exited(pidfd) && (rem == 0 || !poll_in(pidfd.as_raw_fd(), rem)) {
            return;
        }
    }
}

pub(crate) fn create_socketpair() -> Result<(OwnedFd, OwnedFd), PlatformError> {
    let mut sv = [-1 as c_int; 2];
    // SAFETY: `sv` is a valid writable 2-element `c_int` array.
    sys::decode_ret(unsafe {
        sys::syscall4(
            sys::SYS_SOCKETPAIR,
            AF_UNIX,
            SOCK_SEQPACKET | SOCK_CLOEXEC,
            0,
            sv.as_mut_ptr() as usize,
        )
    })
    .map_err(errno_to_platform_error)?;
    Ok((OwnedFd::new(sv[0]), OwnedFd::new(sv[1])))
}

pub(crate) fn send_fd_over_socket(sock_fd: i32, fd_to_send: i32) -> Result<(), PlatformError> {
    let mut byte = [0x55u8; 1];
    let mut iov = IoVec {
        iov_base: byte.as_mut_ptr().cast::<c_void>(),
        iov_len: 1,
    };
    let mut cmsg = CmsgFdBuf {
        cmsg_len: 20, // CMSG_LEN(sizeof(int))
        cmsg_level: SOL_SOCKET,
        cmsg_type: SCM_RIGHTS,
        fd: fd_to_send,
        _pad: 0,
    };
    let msg = MsgHdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: &raw mut iov,
        msg_iovlen: 1,
        msg_control: (&raw mut cmsg).cast::<c_void>(),
        msg_controllen: core::mem::size_of::<CmsgFdBuf>(),
        msg_flags: 0,
        _pad1: 0,
    };
    loop {
        // SAFETY: `sock_fd` is a live `AF_UNIX` `SOCK_SEQPACKET` fd and `msg` points to valid stack structs.
        match sys::decode_ret(unsafe {
            sys::syscall3(
                sys::SYS_SENDMSG,
                sock_fd as isize as usize,
                (&raw const msg) as usize,
                MSG_NOSIGNAL,
            )
        }) {
            Ok(1) => return Ok(()),
            Ok(_) => return Err(PlatformError::Backend(Errno::EIO.raw())),
            Err(e) if e == Errno::EINTR.raw() => continue,
            Err(e) => return Err(errno_to_platform_error(e)),
        }
    }
}

/// Non-blocking receive of an fd sent over an `AF_UNIX` `SOCK_SEQPACKET` socket via `SCM_RIGHTS`.
pub(crate) fn recv_fd_over_socket_nonblock(sock_fd: i32) -> Result<OwnedFd, PlatformError> {
    let mut byte = [0u8; 1];
    let mut iov = IoVec {
        iov_base: byte.as_mut_ptr().cast::<c_void>(),
        iov_len: 1,
    };
    let mut cmsg = CmsgFdBuf {
        cmsg_len: 0,
        cmsg_level: 0,
        cmsg_type: 0,
        fd: -1,
        _pad: 0,
    };
    let mut msg = MsgHdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: &raw mut iov,
        msg_iovlen: 1,
        msg_control: (&raw mut cmsg).cast::<c_void>(),
        msg_controllen: core::mem::size_of::<CmsgFdBuf>(),
        msg_flags: 0,
        _pad1: 0,
    };
    loop {
        // SAFETY: `sock_fd` is a live `AF_UNIX` `SOCK_SEQPACKET` fd and `msg` points to valid stack buffers.
        match sys::decode_ret(unsafe {
            sys::syscall3(
                sys::SYS_RECVMSG,
                sock_fd as isize as usize,
                (&raw mut msg) as usize,
                MSG_CMSG_CLOEXEC | MSG_DONTWAIT,
            )
        }) {
            Ok(1) => {
                if msg.msg_controllen < 20
                    || cmsg.cmsg_len < 20
                    || cmsg.cmsg_level != SOL_SOCKET
                    || cmsg.cmsg_type != SCM_RIGHTS
                    || cmsg.fd < 0
                {
                    if cmsg.fd >= 0 {
                        let _ = sys::close(cmsg.fd);
                    }
                    return Err(PlatformError::Backend(Errno::EIO.raw()));
                }
                return Ok(OwnedFd::new(cmsg.fd));
            }
            Ok(_) => return Err(PlatformError::Backend(Errno::EIO.raw())),
            Err(e) if e == Errno::EINTR.raw() => continue,
            Err(e) => return Err(errno_to_platform_error(e)),
        }
    }
}

pub(crate) fn epoll_create1_cloexec() -> Result<OwnedFd, PlatformError> {
    // SAFETY: `epoll_create1(EPOLL_CLOEXEC)` takes only flags.
    sys::decode_ret(unsafe { sys::syscall1(sys::SYS_EPOLL_CREATE1, EPOLL_CLOEXEC) })
        .map(|fd| OwnedFd::new(fd as i32))
        .map_err(errno_to_platform_error)
}

pub(crate) fn eventfd2_cloexec_nonblock() -> Result<OwnedFd, PlatformError> {
    // SAFETY: `eventfd2(0, EFD_CLOEXEC | EFD_NONBLOCK)` takes only integer args.
    sys::decode_ret(unsafe { sys::syscall2(sys::SYS_EVENTFD2, 0, EFD_CLOEXEC | EFD_NONBLOCK) })
        .map(|fd| OwnedFd::new(fd as i32))
        .map_err(errno_to_platform_error)
}

pub(crate) fn epoll_ctl_add(
    epfd: i32,
    fd: i32,
    events: u32,
    data: u64,
) -> Result<(), PlatformError> {
    let mut ev = EpollEvent { events, data };
    // SAFETY: `ev` is a valid `struct epoll_event` for `EPOLL_CTL_ADD`.
    sys::decode_ret(unsafe {
        sys::syscall4(
            sys::SYS_EPOLL_CTL,
            epfd as isize as usize,
            EPOLL_CTL_ADD,
            fd as isize as usize,
            (&raw mut ev) as usize,
        )
    })
    .map(|_| ())
    .map_err(errno_to_platform_error)
}

pub(crate) fn epoll_ctl_del(epfd: i32, fd: i32) {
    // SAFETY: `EPOLL_CTL_DEL` ignores the event pointer on Linux >= 2.6.9.
    let _ = unsafe {
        sys::syscall4(
            sys::SYS_EPOLL_CTL,
            epfd as isize as usize,
            EPOLL_CTL_DEL,
            fd as isize as usize,
            0,
        )
    };
}
