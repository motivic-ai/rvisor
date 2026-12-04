//! Raw Linux syscall wrappers shared by `LinuxHost` and `ptrace` backends.
//!
//! Architecture-specific syscall numbers and `asm!` traps live in [`aarch64`]
//! and [`x86_64`].

#![allow(dead_code)]

use core::cell::Cell;
use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicU64, Ordering};
use std::sync::Once;

#[allow(unused_imports)]
pub use rvisor_kernel_abi::errno::Errno;
#[allow(unused_imports)]
pub use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_PRIVATE, MAP_SHARED, PROT_EXEC, PROT_NONE,
    PROT_READ, PROT_WRITE,
};
use rvisor_kernel_abi::time::Timespec;
use rvisor_kernel_core::PlatformError;

#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(target_arch = "aarch64")]
pub use aarch64::*;

#[cfg(target_arch = "x86_64")]
mod x86_64;
#[cfg(target_arch = "x86_64")]
pub use x86_64::*;

// Common Linux constants (`uapi/linux/*.h`, identical on aarch64 and x86_64).
pub const AT_FDCWD: isize = -100;
pub const O_RDONLY: usize = 0;
pub const O_RDWR: usize = 2;
pub const O_NONBLOCK: usize = 0o4000;
pub const O_CLOEXEC: usize = 0o200_0000;
pub const O_ACCMODE: usize = 3;
pub const F_GETFL: usize = 3;
pub const F_DUPFD_CLOEXEC: usize = 1030;
pub const F_ADD_SEALS: usize = 1033;
pub const F_SEAL_SEAL: usize = 0x0001;
pub const F_SEAL_SHRINK: usize = 0x0002;
pub const F_SEAL_GROW: usize = 0x0004;
pub const F_SEAL_WRITE: usize = 0x0008;
pub const MFD_CLOEXEC: usize = 0x0001;
pub const MFD_ALLOW_SEALING: usize = 0x0002;
pub const MFD_HUGETLB: usize = 0x0004;
pub const HUGETLBFS_MAGIC: i64 = 0x9584_58f6;
pub const POLLIN: i16 = 0x0001;
pub const MAP_NORESERVE: u32 = 0x4000;
pub const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;
pub const MADV_DONTNEED: usize = 4;
pub const MADV_HUGEPAGE: usize = 14;
pub const MADV_NOHUGEPAGE: usize = 15;
pub const MADV_PAGEOUT: usize = 21;
pub const MADV_POPULATE_READ: usize = 22;
pub const MADV_COLLAPSE: usize = 25;
pub const SEEK_DATA: usize = 3;
pub const SEEK_HOLE: usize = 4;
pub const FALLOC_FL_KEEP_SIZE: usize = 0x01;
pub const FALLOC_FL_PUNCH_HOLE: usize = 0x02;

pub const AF_UNIX: usize = 1;
pub const SOCK_SEQPACKET: usize = 5;
pub const SOCK_CLOEXEC: usize = 0x8_0000;
pub const SOL_SOCKET: c_int = 1;
pub const SCM_RIGHTS: c_int = 1;
pub const MSG_PEEK: usize = 0x0002;
pub const MSG_DONTWAIT: usize = 0x0040;
pub const MSG_NOSIGNAL: usize = 0x4000;
pub const MSG_CMSG_CLOEXEC: usize = 0x4000_0000;

pub const WNOHANG: usize = 0x0000_0001;
pub const WUNTRACED: usize = 0x0000_0002;
pub const __WALL: usize = 0x4000_0000;

pub const CLONE_VM: usize = 0x0000_0100;
pub const CLONE_FS: usize = 0x0000_0200;
pub const CLONE_FILES: usize = 0x0000_0400;
pub const CLONE_SIGHAND: usize = 0x0000_0800;
pub const CLONE_PTRACE: usize = 0x0000_2000;
pub const CLONE_THREAD: usize = 0x0001_0000;
pub const CLONE_SETTLS: usize = 0x0008_0000;
pub const CLONE_CHILD_CLEARTID: usize = 0x0020_0000;
pub const CLONE_CHILD_SETTID: usize = 0x0100_0000;

pub const FUTEX_WAIT: usize = 0;
pub const FUTEX_WAKE: usize = 1;
pub const FUTEX_PRIVATE_FLAG: usize = 128;
pub const FUTEX_WAIT_PRIVATE: usize = FUTEX_WAIT | FUTEX_PRIVATE_FLAG;
pub const FUTEX_WAKE_PRIVATE: usize = FUTEX_WAKE | FUTEX_PRIVATE_FLAG;

pub const PR_SET_PDEATHSIG: usize = 1;

pub const PTRACE_CONT: usize = 7;
pub const PTRACE_ATTACH: usize = 16;
pub const PTRACE_DETACH: usize = 17;
pub const PTRACE_SYSEMU: usize = 31;
pub const PTRACE_SYSEMU_SINGLESTEP: usize = 32;
pub const PTRACE_SETOPTIONS: usize = 0x4200;
pub const PTRACE_GETSIGINFO: usize = 0x4202;
pub const PTRACE_GETREGSET: usize = 0x4204;
pub const PTRACE_SETREGSET: usize = 0x4205;
pub const PTRACE_SEIZE: usize = 0x4206;

pub const PTRACE_O_TRACESYSGOOD: usize = 1;
pub const PTRACE_O_TRACEEXIT: usize = 1 << 6;
pub const PTRACE_O_EXITKILL: usize = 1 << 20;

/// Linux `struct iovec` for `PTRACE_GETREGSET` / `PTRACE_SETREGSET`.
#[repr(C)]
pub struct IoVec {
    pub iov_base: *mut u8,
    pub iov_len: usize,
}

/// Linux 6.5+ `struct cachestat_range` (`include/uapi/linux/mman.h`).
#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct CachestatRange {
    pub off: u64,
    pub len: u64,
}

/// Linux 6.5+ `struct cachestat` (`include/uapi/linux/mman.h`).
#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct Cachestat {
    pub nr_cache: u64,
    pub nr_dirty: u64,
    pub nr_writeback: u64,
    pub nr_evicted: u64,
    pub nr_recently_evicted: u64,
}

/// Linux `struct pollfd` for `ppoll(2)`.
#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct PollFd {
    pub fd: i32,
    pub events: i16,
    pub revents: i16,
}

const _: () = {
    assert!(core::mem::size_of::<CachestatRange>() == 16);
    assert!(core::mem::size_of::<Cachestat>() == 40);
    assert!(core::mem::size_of::<PollFd>() == 8);
    assert!(core::mem::align_of::<PollFd>() == 4);
};

/// Decode a raw Linux syscall return value using Linux's `IS_ERR_VALUE` range `[-4095, -1]`.
#[inline]
pub fn decode_ret(ret: isize) -> Result<usize, i32> {
    if (-4095..0).contains(&ret) {
        Err((-ret) as i32)
    } else {
        Ok(ret as usize)
    }
}

/// Map a positive Linux errno to [`PlatformError`].
#[inline]
pub(crate) fn errno_to_platform_error(errno: i32) -> PlatformError {
    match errno {
        e if e == Errno::ENOMEM.raw() => PlatformError::OutOfMemory,
        e if e == Errno::EINVAL.raw() => PlatformError::InvalidArgument,
        e if e == Errno::ENOSYS.raw() => PlatformError::Unsupported,
        other => PlatformError::Backend(other),
    }
}

#[inline]
pub fn getpid() -> i32 {
    // SAFETY: `getpid` takes no arguments and never fails.
    unsafe { syscall0(SYS_GETPID) as i32 }
}

static GETTID_FORK_GEN: AtomicU64 = AtomicU64::new(1);
static GETTID_ATFORK_ONCE: Once = Once::new();

extern "C" fn bump_gettid_fork_gen() {
    GETTID_FORK_GEN.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "C" {
    fn pthread_atfork(
        prepare: Option<extern "C" fn()>,
        parent: Option<extern "C" fn()>,
        child: Option<extern "C" fn()>,
    ) -> c_int;
}

/// Returns the calling thread's Linux kernel TID (`SYS_gettid`), cached per OS thread
/// and invalidated in child processes after `fork(2)` via `pthread_atfork`.
#[inline]
pub fn gettid() -> i32 {
    thread_local! {
        static CACHED_TID: Cell<(u64, i32)> = const { Cell::new((0, 0)) };
    }
    let fork_gen = GETTID_FORK_GEN.load(Ordering::Relaxed);
    CACHED_TID.with(|cell| {
        let (cached_gen, cached_tid) = cell.get();
        if cached_gen == fork_gen && cached_tid > 0 {
            return cached_tid;
        }
        GETTID_ATFORK_ONCE.call_once(|| {
            // SAFETY: `bump_gettid_fork_gen` performs only an async-signal-safe atomic increment.
            unsafe {
                let _ = pthread_atfork(None, None, Some(bump_gettid_fork_gen));
            }
        });
        let fork_gen = GETTID_FORK_GEN.load(Ordering::Relaxed);
        // SAFETY: `gettid` takes no arguments and never fails.
        let tid = unsafe { syscall0(SYS_GETTID) as i32 };
        cell.set((fork_gen, tid));
        tid
    })
}

#[inline]
pub fn close(fd: i32) -> Result<(), i32> {
    // SAFETY: Closing a file descriptor is safe for the kernel ABI; caller owns `fd`.
    decode_ret(unsafe { syscall1(SYS_CLOSE, fd as isize as usize) }).map(|_| ())
}

/// Create an anonymous memory-backed file descriptor via `memfd_create(2)`.
pub fn memfd_create(name_nul: &[u8], flags: usize) -> Result<i32, i32> {
    if !name_nul.ends_with(&[0]) {
        return Err(Errno::EINVAL.raw());
    }
    // SAFETY: `name_nul` is verified NUL-terminated and valid for the duration of the syscall.
    decode_ret(unsafe { syscall2(SYS_MEMFD_CREATE, name_nul.as_ptr() as usize, flags) })
        .map(|fd| fd as i32)
}

pub fn ftruncate(fd: i32, len: i64) -> Result<(), i32> {
    // SAFETY: Valid `ftruncate` syscall arguments.
    decode_ret(unsafe { syscall2(SYS_FTRUNCATE, fd as isize as usize, len as usize) }).map(|_| ())
}

/// Return the file status flags of `fd` (`fcntl(F_GETFL)`).
pub fn fcntl_getfl(fd: i32) -> Result<usize, i32> {
    // SAFETY: `F_GETFL` takes no pointer argument.
    decode_ret(unsafe { syscall2(SYS_FCNTL, fd as isize as usize, F_GETFL) })
}

/// Duplicate `fd` with `FD_CLOEXEC` set atomically (`fcntl(F_DUPFD_CLOEXEC, 0)`).
pub fn fcntl_dupfd_cloexec(fd: i32) -> Result<i32, i32> {
    // SAFETY: `F_DUPFD_CLOEXEC` takes only the minimum target fd number (`0`).
    decode_ret(unsafe { syscall3(SYS_FCNTL, fd as isize as usize, F_DUPFD_CLOEXEC, 0) })
        .map(|new_fd| new_fd as i32)
}

/// Map memory via `mmap(2)`.
///
/// # Safety
/// Caller must ensure `addr` and `flags` (especially `MAP_FIXED`) do not corrupt
/// active host memory.
pub unsafe fn mmap(
    addr: usize,
    len: usize,
    prot: usize,
    flags: usize,
    fd: i32,
    offset: u64,
) -> Result<usize, i32> {
    decode_ret(unsafe {
        syscall6(
            SYS_MMAP,
            addr,
            len,
            prot,
            flags,
            fd as isize as usize,
            offset as usize,
        )
    })
}

/// Unmap memory via `munmap(2)`.
///
/// # Safety
/// Caller must ensure `[addr, addr + len)` is no longer referenced by any Rust code.
pub unsafe fn munmap(addr: usize, len: usize) -> Result<(), i32> {
    decode_ret(unsafe { syscall2(SYS_MUNMAP, addr, len) }).map(|_| ())
}

/// Move the `len`-byte mapping at `old_addr` onto `new_addr` via `mremap(2)`
/// (`MREMAP_MAYMOVE | MREMAP_FIXED`), replacing whatever is mapped there.
///
/// # Safety
/// Caller must own both ranges, hold no Rust reference into `old_addr..old_addr + len`,
/// and hold no non-atomic Rust reference into `new_addr..new_addr + len` (concurrent
/// atomic references matching the target's single-access guarantees, such as
/// `GuestRam`'s accessors, are permitted in the destination).
pub unsafe fn mremap_fixed(old_addr: usize, len: usize, new_addr: usize) -> Result<usize, i32> {
    const MREMAP_MAYMOVE: usize = 1;
    const MREMAP_FIXED: usize = 2;
    decode_ret(unsafe {
        syscall6(
            SYS_MREMAP,
            old_addr,
            len,
            len,
            MREMAP_MAYMOVE | MREMAP_FIXED,
            new_addr,
            0,
        )
    })
}

/// Change memory protection via `mprotect(2)`.
///
/// # Safety
/// Caller must ensure changing protection of `[addr, addr + len)` upholds Rust memory invariants.
pub unsafe fn mprotect(addr: usize, len: usize, prot: usize) -> Result<(), i32> {
    decode_ret(unsafe { syscall3(SYS_MPROTECT, addr, len, prot) }).map(|_| ())
}

/// Advise kernel on memory usage via `madvise(2)`.
///
/// # Safety
/// Caller must ensure `advice` on `[addr, addr + len)` upholds Rust memory invariants.
pub unsafe fn madvise(addr: usize, len: usize, advice: usize) -> Result<(), i32> {
    decode_ret(unsafe { syscall3(SYS_MADVISE, addr, len, advice) }).map(|_| ())
}

/// Manipulate file space via `fallocate(2)` (e.g. `FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE`).
pub fn fallocate(fd: i32, mode: usize, offset: i64, len: i64) -> Result<(), i32> {
    // SAFETY: Valid `fallocate(2)` integer syscall arguments.
    decode_ret(unsafe {
        syscall4(
            SYS_FALLOCATE,
            fd as isize as usize,
            mode,
            offset as usize,
            len as usize,
        )
    })
    .map(|_| ())
}

/// Reposition file offset via `lseek(2)` (e.g. `SEEK_DATA` / `SEEK_HOLE`).
pub fn lseek(fd: i32, offset: i64, whence: usize) -> Result<i64, i32> {
    // SAFETY: `lseek(2)` takes integer arguments only.
    decode_ret(unsafe { syscall3(SYS_LSEEK, fd as isize as usize, offset as usize, whence) })
        .map(|pos| pos as i64)
}

/// Query page cache statistics via Linux 6.5+ `cachestat(2)`, retrying on `EINTR`.
pub fn cachestat(
    fd: i32,
    range: &CachestatRange,
    out: &mut Cachestat,
    flags: usize,
) -> Result<(), i32> {
    loop {
        // SAFETY: `range` and `out` are valid aligned pointers matching Linux UAPI
        // `struct cachestat_range` and `struct cachestat`.
        let res = decode_ret(unsafe {
            syscall4(
                SYS_CACHESTAT,
                fd as isize as usize,
                (range as *const CachestatRange) as usize,
                (out as *mut Cachestat) as usize,
                flags,
            )
        });
        match res {
            Ok(_) => return Ok(()),
            Err(e) if e == Errno::EINTR.raw() => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Invoke an `ioctl(2)` request, retrying on `EINTR`.
///
/// # Safety
/// Caller must uphold the kernel ABI contract for `request` and `arg`.
pub unsafe fn ioctl(fd: i32, request: usize, arg: usize) -> Result<usize, i32> {
    loop {
        let res = decode_ret(unsafe { syscall3(SYS_IOCTL, fd as isize as usize, request, arg) });
        match res {
            Err(e) if e == Errno::EINTR.raw() => continue,
            other => return other,
        }
    }
}

/// Fill `buf` with cryptographically secure random bytes via `getrandom(2)`,
/// retrying on `EINTR` and short reads.
pub fn getrandom(mut buf: &mut [u8], flags: usize) -> Result<(), i32> {
    while !buf.is_empty() {
        // SAFETY: `buf` points to writable memory of length `buf.len()`.
        let res = decode_ret(unsafe {
            syscall3(SYS_GETRANDOM, buf.as_mut_ptr() as usize, buf.len(), flags)
        });
        match res {
            Ok(0) => return Err(Errno::EIO.raw()),
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e == Errno::EINTR.raw() => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Open a NUL-terminated path via `openat(2)`.
pub fn openat(dirfd: isize, path_nul: &[u8], flags: usize, mode: usize) -> Result<i32, i32> {
    if !path_nul.ends_with(&[0]) {
        return Err(Errno::EINVAL.raw());
    }
    // SAFETY: `path_nul` is verified NUL-terminated and valid for the duration of the syscall.
    decode_ret(unsafe {
        syscall4(
            SYS_OPENAT,
            dirfd as usize,
            path_nul.as_ptr() as usize,
            flags,
            mode,
        )
    })
    .map(|fd| fd as i32)
}

/// Positional read via `pread64(2)`, retrying `EINTR`.
pub fn pread64(fd: i32, buf: &mut [u8], offset: u64) -> Result<usize, i32> {
    loop {
        // SAFETY: `buf` points to writable memory of length `buf.len()`.
        let res = decode_ret(unsafe {
            syscall4(
                SYS_PREAD64,
                fd as isize as usize,
                buf.as_mut_ptr() as usize,
                buf.len(),
                offset as usize,
            )
        });
        match res {
            Err(e) if e == Errno::EINTR.raw() => continue,
            other => return other,
        }
    }
}

/// Return the filesystem magic (`statfs.f_type`) for `fd` via `fstatfs(2)`.
pub fn fstatfs_type(fd: i32) -> Result<i64, i32> {
    // 64-bit Linux `struct statfs` (`uapi/asm-generic/statfs.h`) is 120 bytes with `f_type` first.
    let mut buf = [0i64; 15];
    const _: () = assert!(core::mem::size_of::<[i64; 15]>() == 120);
    // SAFETY: `buf` is 120 bytes, 8-byte aligned, matching 64-bit Linux `struct statfs`.
    decode_ret(unsafe { syscall2(SYS_FSTATFS, fd as isize as usize, buf.as_mut_ptr() as usize) })?;
    Ok(buf[0])
}

/// Create a `userfaultfd(2)` descriptor with `flags`.
pub fn userfaultfd(flags: usize) -> Result<i32, i32> {
    // SAFETY: `userfaultfd(2)` takes an integer flags bitmask only.
    decode_ret(unsafe { syscall1(SYS_USERFAULTFD, flags) }).map(|fd| fd as i32)
}

/// Wait for events on `fds` via `ppoll(2)` without timeout, retrying on `EINTR`.
pub fn ppoll(fds: &mut [PollFd]) -> Result<usize, i32> {
    loop {
        // SAFETY: `fds` points to `fds.len()` writable `struct pollfd` entries; NULL
        // timeout and sigmask leave the signal mask unchanged and wait until ready.
        let res = decode_ret(unsafe {
            syscall6(
                SYS_PPOLL,
                fds.as_mut_ptr() as usize,
                fds.len(),
                0,
                0,
                rvisor_kernel_abi::signal::SIGSET_SIZE,
                0,
            )
        });
        match res {
            Err(e) if e == Errno::EINTR.raw() => continue,
            other => return other,
        }
    }
}

/// Read via `read(2)`, retrying `EINTR`.
pub fn read(fd: i32, buf: &mut [u8]) -> Result<usize, i32> {
    loop {
        // SAFETY: `buf` points to writable memory of length `buf.len()`.
        let res = decode_ret(unsafe {
            syscall3(
                SYS_READ,
                fd as isize as usize,
                buf.as_mut_ptr() as usize,
                buf.len(),
            )
        });
        match res {
            Err(e) if e == Errno::EINTR.raw() => continue,
            other => return other,
        }
    }
}

/// Wait on a futex word using `FUTEX_WAIT` (shared bucket, required for `CLONE_CHILD_CLEARTID`).
#[inline]
pub fn futex_wait(word: &core::sync::atomic::AtomicU32, expected: u32) {
    // SAFETY: `word` is an aligned 4-byte atomic; NULL timeout means wait indefinitely.
    let _ = unsafe {
        syscall6(
            SYS_FUTEX,
            (word as *const core::sync::atomic::AtomicU32) as usize,
            FUTEX_WAIT,
            expected as usize,
            0,
            0,
            0,
        )
    };
}

/// Wait on a process-private futex word using `FUTEX_WAIT_PRIVATE`.
#[inline]
pub fn futex_wait_private(word: &core::sync::atomic::AtomicU32, expected: u32) {
    // SAFETY: `word` is an aligned 4-byte atomic; NULL timeout means wait indefinitely.
    let _ = unsafe {
        syscall6(
            SYS_FUTEX,
            (word as *const core::sync::atomic::AtomicU32) as usize,
            FUTEX_WAIT_PRIVATE,
            expected as usize,
            0,
            0,
            0,
        )
    };
}

/// Wake up to `count` waiters on a process-private futex word using `FUTEX_WAKE_PRIVATE`.
#[inline]
pub fn futex_wake_private(word: &core::sync::atomic::AtomicU32, count: u32) {
    // SAFETY: `word` is an aligned 4-byte atomic.
    let _ = unsafe {
        syscall6(
            SYS_FUTEX,
            (word as *const core::sync::atomic::AtomicU32) as usize,
            FUTEX_WAKE_PRIVATE,
            count as usize,
            0,
            0,
            0,
        )
    };
}

/// Write bytes via `write(2)`, retrying `EINTR`.
pub fn write_all(fd: i32, mut bytes: &[u8]) -> Result<(), i32> {
    while !bytes.is_empty() {
        // SAFETY: `bytes` points to readable memory of length `bytes.len()`.
        let res = decode_ret(unsafe {
            syscall3(
                SYS_WRITE,
                fd as isize as usize,
                bytes.as_ptr() as usize,
                bytes.len(),
            )
        });
        match res {
            Ok(0) => return Err(Errno::EIO.raw()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e == Errno::EINTR.raw() => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Read a Linux clock via the host C library (`clock_gettime(2)`), which uses the
/// kernel vDSO on Linux arm64 and x86-64 for `CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`,
/// and `CLOCK_REALTIME` without trapping into the kernel.
///
/// Falls back to [`clock_gettime_raw`] if the C wrapper returns an error so callers
/// always receive the exact kernel errno.
#[inline]
pub fn clock_gettime(clock_id: i32) -> Result<Timespec, i32> {
    const _: () = {
        assert!(core::mem::size_of::<Timespec>() == 16);
        assert!(core::mem::align_of::<Timespec>() == 8);
    };
    unsafe extern "C" {
        #[link_name = "clock_gettime"]
        fn libc_clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
    }
    let mut ts = Timespec::default();
    // SAFETY: On 64-bit Linux (glibc and musl), `struct timespec` has the exact same
    // 16-byte layout (`i64 tv_sec`, `i64 tv_nsec`) as `Timespec`, and `&mut ts` is valid
    // and properly aligned for writes.
    if unsafe { libc_clock_gettime(clock_id, &mut ts) } == 0 {
        Ok(ts)
    } else {
        clock_gettime_raw(clock_id)
    }
}

/// Read a Linux clock via a raw `SYS_clock_gettime` syscall (bypassing the vDSO).
#[inline]
pub fn clock_gettime_raw(clock_id: i32) -> Result<Timespec, i32> {
    let mut ts = Timespec::default();
    // SAFETY: `&mut ts` is a valid, aligned `struct timespec` output buffer.
    decode_ret(unsafe {
        syscall2(
            SYS_CLOCK_GETTIME,
            clock_id as isize as usize,
            (&mut ts as *mut Timespec) as usize,
        )
    })?;
    Ok(ts)
}

#[inline]
pub fn kill(pid: i32, sig: i32) -> Result<(), i32> {
    // SAFETY: `kill(2)` takes integer arguments.
    decode_ret(unsafe { syscall2(SYS_KILL, pid as isize as usize, sig as isize as usize) })
        .map(|_| ())
}

#[inline]
pub fn tgkill(tgid: i32, tid: i32, sig: i32) -> Result<(), i32> {
    // SAFETY: `tgkill(2)` takes integer arguments.
    decode_ret(unsafe {
        syscall3(
            SYS_TGKILL,
            tgid as isize as usize,
            tid as isize as usize,
            sig as isize as usize,
        )
    })
    .map(|_| ())
}

/// Wait for child/tracee state change via `wait4(2)`, retrying `EINTR`.
pub fn wait4(pid: i32, options: usize) -> Result<(i32, i32), i32> {
    let mut status: i32 = 0;
    loop {
        // SAFETY: `&mut status` is a valid aligned `i32` output location.
        let res = decode_ret(unsafe {
            syscall4(
                SYS_WAIT4,
                pid as isize as usize,
                (&mut status as *mut i32) as usize,
                options,
                0,
            )
        });
        match res {
            Ok(r) => return Ok((r as i32, status)),
            Err(e) if e == Errno::EINTR.raw() => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Raw `rt_sigprocmask(2)` syscall wrapper on 64-bit Linux (`sigsetsize = 8`).
pub fn rt_sigprocmask(how: i32, set: Option<&u64>, oldset: Option<&mut u64>) -> Result<(), i32> {
    let set_ptr = set.map_or(0, |p| (p as *const u64) as usize);
    let old_ptr = oldset.map_or(0, |p| (p as *mut u64) as usize);
    // SAFETY: `set_ptr` and `old_ptr` are either NULL or point to valid 8-byte signal masks.
    decode_ret(unsafe {
        syscall4(
            SYS_RT_SIGPROCMASK,
            how as isize as usize,
            set_ptr,
            old_ptr,
            rvisor_kernel_abi::signal::SIGSET_SIZE,
        )
    })
    .map(|_| ())
}

/// Raw `ptrace(2)` syscall wrapper.
///
/// # Safety
/// Caller must uphold the `ptrace(2)` ABI contract for `request`, `addr`, and `data`.
#[inline]
pub unsafe fn ptrace(request: usize, pid: i32, addr: usize, data: usize) -> Result<usize, i32> {
    decode_ret(unsafe { syscall4(SYS_PTRACE, request, pid as isize as usize, addr, data) })
}

// Linux wait-status helpers (matching `<bits/waitstatus.h>`).
#[inline]
pub const fn wifexited(status: i32) -> bool {
    (status & 0x7f) == 0
}

#[inline]
pub const fn wifsignaled(status: i32) -> bool {
    let term = status & 0x7f;
    term != 0 && term != 0x7f
}

#[inline]
pub const fn wifstopped(status: i32) -> bool {
    (status & 0xff) == 0x7f
}

#[inline]
pub const fn wstopsig(status: i32) -> i32 {
    (status >> 8) & 0xff
}

/// Query host OS page size from `/proc/self/auxv` (`AT_PAGESZ = 6`), cached once.
pub fn host_page_size() -> usize {
    use std::sync::OnceLock;
    static PAGE_SIZE: OnceLock<usize> = OnceLock::new();
    *PAGE_SIZE.get_or_init(|| {
        const AT_NULL: usize = 0;
        const AT_PAGESZ: usize = 6;
        let Ok(fd) = openat(AT_FDCWD, b"/proc/self/auxv\0", O_RDONLY | O_CLOEXEC, 0) else {
            return 4096;
        };
        let mut buf = [0u8; 512];
        let mut off = 0u64;
        let mut found = 4096usize;
        'outer: loop {
            match pread64(fd, &mut buf, off) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let pair_size = 2 * core::mem::size_of::<usize>();
                    let pairs = n / pair_size;
                    if pairs == 0 {
                        break;
                    }
                    for i in 0..pairs {
                        let base = i * pair_size;
                        let key = usize::from_ne_bytes(
                            buf[base..base + core::mem::size_of::<usize>()]
                                .try_into()
                                .unwrap(),
                        );
                        let val = usize::from_ne_bytes(
                            buf[base + core::mem::size_of::<usize>()..base + pair_size]
                                .try_into()
                                .unwrap(),
                        );
                        if key == AT_NULL {
                            break 'outer;
                        }
                        if key == AT_PAGESZ && val >= 4096 && val.is_power_of_two() {
                            found = val;
                            break 'outer;
                        }
                    }
                    off = off.saturating_add((pairs * pair_size) as u64);
                }
            }
        }
        let _ = close(fd);
        found
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" {
        fn fork() -> c_int;
        fn _exit(status: c_int) -> !;
        fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
        fn pipe(fds: *mut c_int) -> c_int;
        fn read(fd: c_int, buf: *mut core::ffi::c_void, count: usize) -> isize;
        fn write(fd: c_int, buf: *const core::ffi::c_void, count: usize) -> isize;
    }

    fn raw_gettid() -> i32 {
        // SAFETY: `SYS_GETTID` takes no arguments and cannot fail.
        unsafe { syscall0(SYS_GETTID) as i32 }
    }

    #[test]
    fn gettid_matches_raw_syscall_across_threads_and_fork() {
        let main_raw = raw_gettid();
        assert_eq!(gettid(), main_raw);
        assert_eq!(gettid(), main_raw);

        let worker_match = std::thread::spawn(|| {
            let raw = raw_gettid();
            let first = gettid();
            let second = gettid();
            assert_eq!(first, raw);
            assert_eq!(second, raw);
            raw
        })
        .join()
        .expect("worker thread");
        assert_ne!(worker_match, main_raw);
        assert_eq!(gettid(), main_raw);

        // Prime TLS cache on this thread, then verify a `fork()` child invalidates it.
        let mut fds = [0 as c_int; 2];
        // SAFETY: `fds` is a valid 2-element array.
        assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: Child only uses async-signal-safe `gettid` (atomic load + raw syscall), `write`, and `_exit`.
        let pid = unsafe { fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            let _ = close(fds[0]);
            let cached = gettid();
            let raw = raw_gettid();
            let mut payload = [0u8; 8];
            payload[0..4].copy_from_slice(&cached.to_le_bytes());
            payload[4..8].copy_from_slice(&raw.to_le_bytes());
            let _ = unsafe { write(fds[1], payload.as_ptr().cast(), payload.len()) };
            let _ = close(fds[1]);
            unsafe { _exit(0) };
        }
        let _ = close(fds[1]);
        let mut buf = [0u8; 8];
        let mut got = 0usize;
        while got < buf.len() {
            let n = unsafe { read(fds[0], buf[got..].as_mut_ptr().cast(), buf.len() - got) };
            assert!(n > 0, "short read from fork child");
            got += n as usize;
        }
        let _ = close(fds[0]);
        let mut status: c_int = 0;
        let waited = unsafe { waitpid(pid, &raw mut status, 0) };
        assert_eq!(waited, pid);
        assert!(wifexited(status) && ((status >> 8) & 0xff) == 0);

        let child_cached = i32::from_le_bytes(buf[0..4].try_into().unwrap());
        let child_raw = i32::from_le_bytes(buf[4..8].try_into().unwrap());
        assert_eq!(child_cached, child_raw);
        assert_ne!(child_cached, main_raw);
        assert_eq!(gettid(), main_raw);
    }

    #[test]
    fn errno_to_platform_error_maps_standard_errnos() {
        assert_eq!(
            errno_to_platform_error(Errno::ENOMEM.raw()),
            PlatformError::OutOfMemory
        );
        assert_eq!(
            errno_to_platform_error(Errno::EINVAL.raw()),
            PlatformError::InvalidArgument
        );
        assert_eq!(
            errno_to_platform_error(Errno::ENOSYS.raw()),
            PlatformError::Unsupported
        );
        assert_eq!(
            errno_to_platform_error(Errno::ESRCH.raw()),
            PlatformError::Backend(Errno::ESRCH.raw())
        );
        assert_eq!(
            errno_to_platform_error(Errno::EIO.raw()),
            PlatformError::Backend(Errno::EIO.raw())
        );
    }

    #[test]
    fn memfd_create_and_openat_reject_missing_nul_terminator() {
        assert_eq!(memfd_create(b"no-nul", 0), Err(Errno::EINVAL.raw()));
        assert_eq!(memfd_create(b"", 0), Err(Errno::EINVAL.raw()));
        assert_eq!(
            openat(AT_FDCWD, b"no-nul", O_RDONLY, 0),
            Err(Errno::EINVAL.raw())
        );
        assert_eq!(openat(AT_FDCWD, b"", O_RDONLY, 0), Err(Errno::EINVAL.raw()));
    }
}
