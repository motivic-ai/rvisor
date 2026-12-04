//! Isolated, documented Linux syscall wrappers for `rvisor-warden-gpuio`.
//!
//! Every raw OS interaction (`memfd_create`, `mmap`, `munmap`, `futex`,
//! `epoll`, `eventfd`, `ioctl`, `SCM_RIGHTS` `sendmsg`/`recvmsg`) lives here
//! behind safe Rust boundaries.

use std::ffi::CString;
use std::io;
use std::mem::{self, MaybeUninit};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr;
use std::sync::atomic::AtomicU32;
use std::time::{Duration, Instant};

use crate::error::{BrokerError, Result};

/// Maximum file descriptors transferred in a single `SCM_RIGHTS` control message.
pub const MAX_SCM_FDS: usize = 2;

/// Returns the host OS page size in bytes.
pub fn page_size() -> usize {
    // SAFETY: `sysconf(_SC_PAGESIZE)` is a read-only POSIX query with no memory hazards.
    let sz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if sz <= 0 { 4096 } else { sz as usize }
}

/// Creates a sealed `MFD_CLOEXEC | MFD_ALLOW_SEALING` anonymous memory file sized to `len` bytes.
///
/// Immediately seals the size (`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`) so no peer sharing
/// the descriptor can truncate it to trigger `SIGBUS` in the broker.
pub fn create_memfd(name: &str, len: usize) -> Result<OwnedFd> {
    let cname = CString::new(name)
        .map_err(|_| BrokerError::InvalidArgument("memfd name contains NUL byte".into()))?;
    // SAFETY: `cname` is a valid NUL-terminated string; `MFD_CLOEXEC | MFD_ALLOW_SEALING`
    // prevents FD leaks across exec and permits size sealing below.
    let fd =
        unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if fd < 0 {
        return Err(BrokerError::last_os_error("memfd_create"));
    }
    // SAFETY: `fd >= 0` is a newly created file descriptor owned by this function.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let off_len = libc::off_t::try_from(len)
        .map_err(|_| BrokerError::InvalidArgument(format!("memfd size {len} overflows off_t")))?;
    // SAFETY: `owned` is a valid open memfd and `off_len >= 0`.
    let rc = unsafe { libc::ftruncate(owned.as_raw_fd(), off_len) };
    if rc != 0 {
        return Err(BrokerError::last_os_error("ftruncate(memfd)"));
    }
    let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    // SAFETY: `owned` is a valid open memfd created with `MFD_ALLOW_SEALING`.
    let seal_rc = unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_ADD_SEALS, seals) };
    if seal_rc != 0 {
        return Err(BrokerError::last_os_error("fcntl(F_ADD_SEALS)"));
    }
    Ok(owned)
}

/// Returns `(st_dev, st_ino, st_size)` for an open file descriptor via `fstat`.
pub fn fstat_identity(fd: RawFd) -> Result<(u64, u64, u64)> {
    let mut st = MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `st` points to writable stack storage for `libc::stat`.
    let rc = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
    if rc != 0 {
        return Err(BrokerError::last_os_error("fstat"));
    }
    // SAFETY: `fstat` succeeded and initialized `st`.
    let st = unsafe { st.assume_init() };
    let size = u64::try_from(st.st_size).unwrap_or(0);
    #[allow(clippy::unnecessary_cast)]
    Ok((st.st_dev as u64, st.st_ino as u64, size))
}

/// Returns character-device metadata (`S_ISCHR`, major, minor) for an open descriptor via `fstat`.
pub fn fstat_device(fd: RawFd) -> Result<crate::nv_query::DeviceStat> {
    let mut st = MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `st` points to writable stack storage for `libc::stat`.
    let rc = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
    if rc != 0 {
        return Err(BrokerError::last_os_error("fstat"));
    }
    // SAFETY: `fstat` succeeded and initialized `st`.
    let st = unsafe { st.assume_init() };
    let is_char_device = (st.st_mode & libc::S_IFMT) == libc::S_IFCHR;
    let (major, minor) = if is_char_device {
        // SAFETY: `libc::major` / `libc::minor` are pure bit-extraction helpers on `dev_t`.
        #[allow(clippy::unnecessary_cast)]
        (
            libc::major(st.st_rdev) as u32,
            libc::minor(st.st_rdev) as u32,
        )
    } else {
        (0, 0)
    };
    Ok(crate::nv_query::DeviceStat {
        is_char_device,
        major,
        minor,
    })
}

/// Maps `[offset, offset + len)` of `fd` at the exact virtual address `fixed_addr`
/// using `MAP_SHARED | MAP_FIXED_NOREPLACE`.
///
/// Fails with [`BrokerError::ArenaAddressMismatch`] if `fixed_addr` is already occupied
/// or cannot be mapped at the exact requested address.
pub fn mmap_fixed_noreplace(fd: RawFd, fixed_addr: u64, len: usize) -> Result<*mut u8> {
    if fixed_addr == 0 || len == 0 {
        return Err(BrokerError::InvalidArgument(
            "mmap_fixed_noreplace requires non-zero address and length".into(),
        ));
    }
    let page = page_size() as u64;
    if !fixed_addr.is_multiple_of(page) || !(len as u64).is_multiple_of(page) {
        return Err(BrokerError::InvalidArgument(format!(
            "arena address ({fixed_addr:#x}) and size ({len}) must be page-aligned ({page})"
        )));
    }

    let addr = usize::try_from(fixed_addr).map_err(|_| {
        BrokerError::InvalidArgument(format!("arena address {fixed_addr:#x} overflows usize"))
    })?;

    // SAFETY: `MAP_FIXED_NOREPLACE` atomically fails with `EEXIST` instead of clobbering
    // any existing mapping. `fd` is a valid open shared-memory descriptor sized >= `len`.
    let mapped = unsafe {
        libc::mmap(
            addr as *mut libc::c_void,
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_FIXED_NOREPLACE,
            fd,
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        let io_err = io::Error::last_os_error();
        return Err(BrokerError::ArenaAddressMismatch {
            expected: fixed_addr,
            detail: format!("mmap(MAP_FIXED_NOREPLACE) failed: {io_err}"),
        });
    }
    let actual = mapped as usize as u64;
    if actual != fixed_addr {
        // SAFETY: Unmap the unexpected address before returning an error.
        unsafe {
            libc::munmap(mapped, len);
        }
        return Err(BrokerError::ArenaAddressMismatch {
            expected: fixed_addr,
            detail: format!("kernel mapped arena at {actual:#x} instead of {fixed_addr:#x}"),
        });
    }
    Ok(mapped.cast::<u8>())
}

/// Maps `[offset, offset + len)` of `fd` at a kernel-chosen virtual address with `MAP_SHARED`.
pub fn mmap_shared(fd: RawFd, offset: u64, len: usize, prot: i32) -> Result<*mut u8> {
    if len == 0 {
        return Err(BrokerError::InvalidArgument(
            "mmap length must be non-zero".into(),
        ));
    }
    let off = libc::off_t::try_from(offset).map_err(|_| {
        BrokerError::InvalidArgument(format!("mmap offset {offset} overflows off_t"))
    })?;
    // SAFETY: `addr = null` asks the kernel for a fresh unused VA range; caller owns unmapping.
    let mapped = unsafe { libc::mmap(ptr::null_mut(), len, prot, libc::MAP_SHARED, fd, off) };
    if mapped == libc::MAP_FAILED {
        return Err(BrokerError::last_os_error("mmap"));
    }
    Ok(mapped.cast::<u8>())
}

/// Maps `runs` (`(fd, offset, len)`) contiguously into a freshly reserved
/// virtual address range using `MAP_SHARED | MAP_FIXED`, returning `(base, total_len)`.
///
/// Reserves `[base, base + total_len)` with `PROT_NONE | MAP_PRIVATE | MAP_ANONYMOUS`
/// first so `MAP_FIXED` only populates the fresh reservation and can never clobber
/// an unrelated mapping. On any failure partway through, unmaps the entire
/// reservation before returning the error.
pub fn mmap_shared_scatter(runs: &[(RawFd, u64, usize)], prot: i32) -> Result<(*mut u8, usize)> {
    if runs.is_empty() {
        return Err(BrokerError::InvalidArgument(
            "scatter mmap requires at least one run".into(),
        ));
    }
    let page = page_size();
    let mut total_len: usize = 0;
    for &(_fd, offset, len) in runs {
        if len == 0 || !len.is_multiple_of(page) {
            return Err(BrokerError::InvalidArgument(format!(
                "scatter mmap run length {len} must be non-zero and page-aligned ({page})"
            )));
        }
        if !offset.is_multiple_of(page as u64) {
            return Err(BrokerError::InvalidArgument(format!(
                "scatter mmap run offset {offset} is not page-aligned ({page})"
            )));
        }
        let end_off = offset.checked_add(len as u64).ok_or_else(|| {
            BrokerError::InvalidArgument("scatter mmap run offset + len overflows u64".into())
        })?;
        if libc::off_t::try_from(offset).is_err() || libc::off_t::try_from(end_off).is_err() {
            return Err(BrokerError::InvalidArgument(format!(
                "scatter mmap run [{offset}, {end_off}) overflows off_t"
            )));
        }
        total_len = total_len.checked_add(len).ok_or_else(|| {
            BrokerError::InvalidArgument("scatter mmap total length overflows usize".into())
        })?;
    }
    if total_len > isize::MAX as usize {
        return Err(BrokerError::InvalidArgument(
            "scatter mmap total length exceeds isize::MAX".into(),
        ));
    }

    // SAFETY: `addr = null` reserves an unused `[base, base + total_len)` virtual span.
    let base = unsafe {
        libc::mmap(
            ptr::null_mut(),
            total_len,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if base == libc::MAP_FAILED {
        return Err(BrokerError::last_os_error("mmap(scatter_reserve)"));
    }

    let mut cur: usize = 0;
    for &(fd, offset, len) in runs {
        // SAFETY: `cur + len <= total_len <= isize::MAX`, so `target` lies strictly
        // inside the fresh `[base, base + total_len)` reservation we exclusively own.
        let target = unsafe { base.cast::<u8>().add(cur).cast::<libc::c_void>() };
        let off = offset as libc::off_t;
        // SAFETY: `MAP_FIXED` replaces only our own `PROT_NONE` sub-range `[target, target + len)`.
        let mapped = unsafe {
            libc::mmap(
                target,
                len,
                prot,
                libc::MAP_SHARED | libc::MAP_FIXED,
                fd,
                off,
            )
        };
        if mapped == libc::MAP_FAILED {
            let err = BrokerError::last_os_error("mmap(scatter_fixed)");
            // SAFETY: Unmaps the entire reservation including all runs mapped so far.
            unsafe {
                libc::munmap(base, total_len);
            }
            return Err(err);
        }
        if mapped != target {
            // SAFETY: Unmaps both the unexpected mapping (if distinct) and the reservation.
            unsafe {
                libc::munmap(mapped, len);
                libc::munmap(base, total_len);
            }
            return Err(BrokerError::Internal(
                "mmap(MAP_FIXED) returned unexpected address".into(),
            ));
        }
        cur += len;
    }

    Ok((base.cast::<u8>(), total_len))
}

/// Maps `len` private anonymous read-write bytes followed by one `PROT_NONE` guard page.
///
/// The caller owns the mapping and unmaps it with `munmap_region(ptr, len + page_size())`.
pub fn mmap_anon_guarded(len: usize) -> Result<*mut u8> {
    let page = page_size();
    if len == 0 || !len.is_multiple_of(page) {
        return Err(BrokerError::InvalidArgument(format!(
            "guarded mapping length {len} must be a non-zero multiple of {page}"
        )));
    }
    let total = len
        .checked_add(page)
        .ok_or_else(|| BrokerError::InvalidArgument("guarded mapping overflow".into()))?;
    // SAFETY: `addr = null` asks the kernel for a fresh unused VA range; caller owns unmapping.
    let mapped = unsafe {
        libc::mmap(
            ptr::null_mut(),
            total,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        return Err(BrokerError::last_os_error("mmap"));
    }
    let base = mapped.cast::<u8>();
    // SAFETY: `[base + len, base + total)` is the last page of the mapping created above.
    let rc = unsafe { libc::mprotect(base.add(len).cast(), page, libc::PROT_NONE) };
    if rc != 0 {
        let err = BrokerError::last_os_error("mprotect");
        // SAFETY: unmapping the mapping created above, which nothing references yet.
        let _ = unsafe { munmap_region(base, total) };
        return Err(err);
    }
    Ok(base)
}

/// Unmaps a previously `mmap`'d region.
///
/// # Safety
/// `ptr` and `len` must match an active mapping owned by the caller with no remaining
/// references into `[ptr, ptr + len)`.
pub unsafe fn munmap_region(ptr: *mut u8, len: usize) -> Result<()> {
    // SAFETY: Enforced by caller's safety contract.
    let rc = unsafe { libc::munmap(ptr.cast::<libc::c_void>(), len) };
    if rc != 0 {
        return Err(BrokerError::last_os_error("munmap"));
    }
    Ok(())
}

/// Opens a validated canonical host path with `O_CLOEXEC | O_NOFOLLOW` forced on.
pub fn open_cloexec(path: &str, flags: i32) -> Result<OwnedFd> {
    let cpath = CString::new(path)
        .map_err(|_| BrokerError::PathNotAllowed("path contains interior NUL byte".into()))?;
    // SAFETY: `cpath` is NUL-terminated; `O_CLOEXEC | O_NOFOLLOW` closes exec-leak and
    // leaf symlink-swap TOCTOU windows; `O_CREAT` is rejected by caller so mode is unused.
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            0,
        )
    };
    if fd < 0 {
        return Err(BrokerError::last_os_error("open"));
    }
    // SAFETY: `fd >= 0` is a newly opened descriptor owned by this function.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Executes a raw host `ioctl(fd, request, arg)`.
///
/// # Safety
/// `fd` must be a valid open host descriptor held alive across the call. If `arg` is a
/// pointer into the shared arena, the pointed-to range must be within the live arena
/// mapping.
pub unsafe fn raw_ioctl(fd: RawFd, request: u64, arg: *mut libc::c_void) -> Result<i32> {
    // SAFETY: Enforced by caller; `request as libc::Ioctl` matches Linux glibc/musl signature.
    let rc = unsafe { libc::ioctl(fd, request as libc::Ioctl, arg) };
    if rc < 0 {
        return Err(BrokerError::last_os_error("ioctl"));
    }
    Ok(rc)
}

/// Cross-process Linux `FUTEX_WAIT` (shared futex; no `FUTEX_PRIVATE_FLAG`).
#[inline]
pub fn futex_wait(word: &AtomicU32, expected: u32) {
    // SAFETY: `word` is an aligned `AtomicU32` in shared memory; every variadic integer
    // argument is widened to `libc::c_long` for x86-64/AArch64/musl ABI portability.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            word as *const AtomicU32 as *const u32,
            libc::FUTEX_WAIT as libc::c_long,
            expected as libc::c_long,
            ptr::null::<libc::timespec>(),
            ptr::null::<u32>(),
            0 as libc::c_long,
        );
    }
}

/// [`futex_wait`] bounded by `timeout`; returns `false` when the wait timed out or a signal
/// handler without `SA_RESTART` interrupted it (the warden's vCPU kick is one).
#[inline]
pub fn futex_wait_timeout(word: &AtomicU32, expected: u32, timeout: Duration) -> bool {
    let ts = libc::timespec {
        tv_sec: timeout.as_secs() as _,
        tv_nsec: timeout.subsec_nanos() as _,
    };
    // SAFETY: as in `futex_wait`; `ts` is a valid relative timeout that outlives the call.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_futex,
            word as *const AtomicU32 as *const u32,
            libc::FUTEX_WAIT as libc::c_long,
            expected as libc::c_long,
            &ts as *const libc::timespec,
            ptr::null::<u32>(),
            0 as libc::c_long,
        )
    };
    !(rc < 0
        && matches!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ETIMEDOUT | libc::EINTR)
        ))
}

/// Cross-process Linux `FUTEX_WAKE` (shared futex; no `FUTEX_PRIVATE_FLAG`).
#[inline]
pub fn futex_wake(word: &AtomicU32, count: i32) {
    // SAFETY: `word` is an aligned `AtomicU32` in shared memory; every variadic integer
    // argument is widened to `libc::c_long` for x86-64/AArch64/musl ABI portability.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            word as *const AtomicU32 as *const u32,
            libc::FUTEX_WAKE as libc::c_long,
            count as libc::c_long,
            ptr::null::<libc::timespec>(),
            ptr::null::<u32>(),
            0 as libc::c_long,
        );
    }
}

/// Creates a non-blocking, close-on-exec Linux `eventfd`.
pub fn create_eventfd() -> Result<OwnedFd> {
    // SAFETY: `eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC)` has no pointer arguments.
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 {
        return Err(BrokerError::last_os_error("eventfd"));
    }
    // SAFETY: `fd >= 0` is a newly created descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Signals an `eventfd` by writing `1u64`, ignoring `EAGAIN` if already saturated.
pub fn signal_eventfd(fd: RawFd) {
    let val: u64 = 1;
    // SAFETY: `val` is an 8-byte aligned stack variable; writing 8 bytes to an eventfd is valid.
    unsafe {
        let _ = libc::write(fd, (&val as *const u64).cast(), mem::size_of::<u64>());
    }
}

/// Creates a close-on-exec pipe `(read, write)` whose write end alone is non-blocking.
pub fn create_notify_pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element `c_int` array for `pipe2` to fill.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err(BrokerError::last_os_error("pipe2"));
    }
    // SAFETY: `pipe2` succeeded, so both entries are newly created descriptors.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    // SAFETY: `F_SETFL` on an open descriptor has no pointer arguments.
    if unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        return Err(BrokerError::last_os_error("fcntl(F_SETFL, O_NONBLOCK)"));
    }
    Ok((read, write))
}

/// Writes one byte to a non-blocking pipe, ignoring `EAGAIN` (unread bytes already wake the reader).
pub fn signal_pipe(fd: RawFd) {
    let byte = 1u8;
    // SAFETY: `byte` is a valid 1-byte stack buffer.
    unsafe {
        let _ = libc::write(fd, (&byte as *const u8).cast(), 1);
    }
}

/// Creates a close-on-exec Linux `epoll` instance.
pub fn epoll_create() -> Result<OwnedFd> {
    // SAFETY: `epoll_create1(EPOLL_CLOEXEC)` has no pointer arguments.
    let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if fd < 0 {
        return Err(BrokerError::last_os_error("epoll_create1"));
    }
    // SAFETY: `fd >= 0` is a newly created descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Registers, modifies, or deletes an FD in an `epoll` instance.
pub fn epoll_ctl(epfd: RawFd, op: i32, target_fd: RawFd, events: u32, token: u64) -> Result<()> {
    let mut ev = libc::epoll_event { events, u64: token };
    let ev_ptr = if op == libc::EPOLL_CTL_DEL {
        ptr::null_mut()
    } else {
        &mut ev as *mut libc::epoll_event
    };
    // SAFETY: `epfd` and `target_fd` are open descriptors and `ev_ptr` is valid for `ADD`/`MOD`.
    let rc = unsafe { libc::epoll_ctl(epfd, op, target_fd, ev_ptr) };
    if rc != 0 {
        return Err(BrokerError::last_os_error("epoll_ctl"));
    }
    Ok(())
}

/// Waits for `epoll` events, retrying transparently on `EINTR`.
pub fn epoll_wait(epfd: RawFd, events: &mut [libc::epoll_event], timeout_ms: i32) -> Result<usize> {
    loop {
        // SAFETY: `events` is a valid mutable buffer of `events.len()` entries.
        let rc =
            unsafe { libc::epoll_wait(epfd, events.as_mut_ptr(), events.len() as i32, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(BrokerError::from_errno(
                err.raw_os_error().unwrap_or(libc::EIO),
                "epoll_wait",
            ));
        }
        return Ok(rc as usize);
    }
}

/// Performs a non-blocking `poll(2)` (`timeout = 0`) on a single descriptor.
pub fn poll_once_nonblocking(fd: RawFd, events: i16) -> Result<i16> {
    let mut pfd = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    loop {
        // SAFETY: `pfd` is a valid stack `pollfd` struct.
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(BrokerError::from_errno(
                err.raw_os_error().unwrap_or(libc::EIO),
                "poll",
            ));
        }
        return Ok(pfd.revents);
    }
}

/// Polls two descriptors with an infinite timeout, retrying on `EINTR`.
pub fn poll_two(fd0: RawFd, fd1: RawFd) -> Result<(i16, i16)> {
    let mut pfds = [
        libc::pollfd {
            fd: fd0,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: fd1,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        // SAFETY: `pfds` is a valid 2-element array on the stack.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(BrokerError::from_errno(
                err.raw_os_error().unwrap_or(libc::EIO),
                "poll",
            ));
        }
        return Ok((pfds[0].revents, pfds[1].revents));
    }
}

/// The longest wait a bounded send asks `poll` for before it tries a full socket again. A Linux
/// Unix stream socket reports `POLLOUT` only once most of its buffer is free, which is later
/// than a small frame fits.
const SEND_PROBE: Duration = Duration::from_millis(10);

/// Asks `poll` to wait until `fd` may take more bytes, for `left` in whole milliseconds and at
/// least one. Returns as well on a signal and when the socket has an error or a hangup to report.
fn wait_writable(fd: RawFd, left: Duration) -> Result<()> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
    // SAFETY: `pfd` is a valid stack `pollfd` struct.
    let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(BrokerError::from_errno(
                err.raw_os_error().unwrap_or(libc::EIO),
                "poll",
            ));
        }
    }
    Ok(())
}

/// Sends `[header, payload]` over an `AF_UNIX` `SOCK_STREAM` socket with `MSG_NOSIGNAL`,
/// attaching `fds` via `SCM_RIGHTS` to the first bytes that are sent.
///
/// With `within`, no send blocks, and the time is counted from a clock reading taken once the
/// arguments are checked. The first attempt follows with no wait, and each later one is made only
/// after a reading that found less than `within` gone; an attempt so admitted may start or
/// finish later than that. A frame still incomplete when a reading finds the time gone fails
/// with `ETIMEDOUT`, a part of it possibly written. Between attempts on a full socket the wait
/// asked of `poll` is at most [`SEND_PROBE`]. Without `within` the sends are made in the
/// socket's own mode: they block on a blocking socket.
pub fn send_with_fds(
    sock_fd: RawFd,
    header: &[u8],
    payload: &[u8],
    fds: &[RawFd],
    within: Option<Duration>,
) -> Result<()> {
    if fds.len() > MAX_SCM_FDS {
        return Err(BrokerError::InvalidArgument(format!(
            "cannot send {} fds in one frame (max {MAX_SCM_FDS})",
            fds.len()
        )));
    }
    let total_len = header.len() + payload.len();
    if total_len == 0 {
        return Err(BrokerError::InvalidArgument(
            "cannot send zero-length frame".into(),
        ));
    }

    let bound = within.map(|within| (Instant::now(), within));
    let flags = libc::MSG_NOSIGNAL | bound.map_or(0, |_| libc::MSG_DONTWAIT);
    let mut sent = 0usize;
    let mut fds_pending = !fds.is_empty();
    let mut tried = false;

    // Aligned control buffer sized for up to `MAX_SCM_FDS` file descriptors.
    #[repr(C)]
    union CmsgBuf {
        _align: libc::cmsghdr,
        buf: [u8; 64],
    }

    while sent < total_len {
        if let Some((start, within)) = bound
            && tried
            && start.elapsed() >= within
        {
            return Err(BrokerError::from_errno(libc::ETIMEDOUT, "sendmsg"));
        }
        tried = true;
        let mut iov = [
            libc::iovec {
                iov_base: ptr::null_mut(),
                iov_len: 0,
            },
            libc::iovec {
                iov_base: ptr::null_mut(),
                iov_len: 0,
            },
        ];
        let iov_len = if sent < header.len() {
            iov[0] = libc::iovec {
                iov_base: header[sent..].as_ptr() as *mut libc::c_void,
                iov_len: header.len() - sent,
            };
            if !payload.is_empty() {
                iov[1] = libc::iovec {
                    iov_base: payload.as_ptr() as *mut libc::c_void,
                    iov_len: payload.len(),
                };
                2
            } else {
                1
            }
        } else {
            let p_off = sent - header.len();
            iov[0] = libc::iovec {
                iov_base: payload[p_off..].as_ptr() as *mut libc::c_void,
                iov_len: payload.len() - p_off,
            };
            1
        };

        let mut cbuf = CmsgBuf { buf: [0u8; 64] };
        // SAFETY: `msghdr` is a plain C struct; zero-initialization is valid.
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_iov = iov.as_mut_ptr();
        msg.msg_iovlen = iov_len as _;

        if fds_pending {
            let data_len = mem::size_of_val(fds);
            // SAFETY: `CMSG_SPACE` computes aligned control buffer length for `data_len`.
            let cmsg_space = unsafe { libc::CMSG_SPACE(data_len as u32) } as usize;
            assert!(cmsg_space <= 64, "CmsgBuf too small for MAX_SCM_FDS");
            // SAFETY: Accessing `cbuf.buf` inside aligned union.
            msg.msg_control = unsafe { cbuf.buf.as_mut_ptr() }.cast::<libc::c_void>();
            msg.msg_controllen = cmsg_space as _;

            // SAFETY: `msg_control` and `msg_controllen` are validly set above.
            let cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
            assert!(!cmsg.is_null());
            // SAFETY: `cmsg` points into `cbuf` with space for `data_len` bytes.
            unsafe {
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(data_len as u32) as _;
                ptr::copy_nonoverlapping(
                    fds.as_ptr().cast::<u8>(),
                    libc::CMSG_DATA(cmsg),
                    data_len,
                );
            }
        }

        // SAFETY: `msg` points to valid stack buffers (`iov`, `cbuf`) and `sock_fd` is open.
        let n = unsafe { libc::sendmsg(sock_fd, &msg, flags) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if let Some((start, within)) = bound
                && err.kind() == io::ErrorKind::WouldBlock
            {
                let left = within.saturating_sub(start.elapsed());
                if !left.is_zero() {
                    wait_writable(sock_fd, left.min(SEND_PROBE))?;
                }
                continue;
            }
            if err.kind() == io::ErrorKind::BrokenPipe
                || err.kind() == io::ErrorKind::ConnectionReset
            {
                return Err(BrokerError::Closed);
            }
            return Err(BrokerError::from_errno(
                err.raw_os_error().unwrap_or(libc::EIO),
                "sendmsg",
            ));
        }
        if n == 0 {
            return Err(BrokerError::Closed);
        }
        sent += n as usize;
        fds_pending = false;
    }

    Ok(())
}

/// Receives bytes and any attached `SCM_RIGHTS` file descriptors from `sock_fd`
/// using `recvmsg(..., MSG_CMSG_CLOEXEC)`.
///
/// Returns `Ok(0)` on clean EOF.
pub fn recv_with_fds(sock_fd: RawFd, dst: &mut [u8], out_fds: &mut Vec<OwnedFd>) -> Result<usize> {
    #[repr(C)]
    union CmsgBuf {
        _align: libc::cmsghdr,
        buf: [u8; 128],
    }

    loop {
        let mut iov = libc::iovec {
            iov_base: dst.as_mut_ptr().cast::<libc::c_void>(),
            iov_len: dst.len(),
        };
        let mut cbuf = CmsgBuf { buf: [0u8; 128] };
        // SAFETY: `msghdr` is a plain C struct; zero-initialization is valid.
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        // SAFETY: `cbuf.buf` is 128 bytes aligned for `cmsghdr`.
        msg.msg_control = unsafe { cbuf.buf.as_mut_ptr() }.cast::<libc::c_void>();
        msg.msg_controllen = 128;

        // SAFETY: `msg` references valid stack buffers and `MSG_CMSG_CLOEXEC` marks
        // received FDs close-on-exec atomically.
        let n = unsafe { libc::recvmsg(sock_fd, &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::ConnectionReset {
                return Err(BrokerError::Closed);
            }
            return Err(BrokerError::from_errno(
                err.raw_os_error().unwrap_or(libc::EIO),
                "recvmsg",
            ));
        }

        // Extract every received FD before inspecting truncation so none leak.
        let mut received = Vec::new();
        // SAFETY: Iterating `CMSG_FIRSTHDR`/`CMSG_NXTHDR` over `msg` populated by `recvmsg`.
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let cmsg_len = (*cmsg).cmsg_len as usize;
                    let hdr_len = libc::CMSG_LEN(0) as usize;
                    if cmsg_len >= hdr_len {
                        let data_len = cmsg_len - hdr_len;
                        let fd_count = data_len / mem::size_of::<RawFd>();
                        let data_ptr = libc::CMSG_DATA(cmsg);
                        for i in 0..fd_count {
                            let mut raw_fd: RawFd = -1;
                            ptr::copy_nonoverlapping(
                                data_ptr.add(i * mem::size_of::<RawFd>()),
                                (&mut raw_fd as *mut RawFd).cast::<u8>(),
                                mem::size_of::<RawFd>(),
                            );
                            if raw_fd >= 0 {
                                received.push(OwnedFd::from_raw_fd(raw_fd));
                            }
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }

        if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
            // Drop `received` to close any partially delivered FDs.
            drop(received);
            return Err(BrokerError::Protocol(
                "ancillary SCM_RIGHTS control message truncated (MSG_CTRUNC)".into(),
            ));
        }

        if received.len() > MAX_SCM_FDS {
            // Drop `received` to close every excess FD immediately.
            let count = received.len();
            drop(received);
            return Err(BrokerError::Protocol(format!(
                "received {count} SCM_RIGHTS fds in one control message (max {MAX_SCM_FDS})"
            )));
        }

        out_fds.extend(received);
        return Ok(n as usize);
    }
}

/// Duplicates an existing descriptor with `F_DUPFD_CLOEXEC`.
pub fn dup_cloexec(fd: RawFd) -> Result<OwnedFd> {
    // SAFETY: `F_DUPFD_CLOEXEC` duplicates an open FD with close-on-exec set atomically.
    let new_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if new_fd < 0 {
        return Err(BrokerError::last_os_error("fcntl(F_DUPFD_CLOEXEC)"));
    }
    // SAFETY: `new_fd >= 0` is a newly created descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(new_fd) })
}

/// Writes all bytes to a raw file descriptor (used for `--ready-fd` signaling).
pub fn write_all_raw(fd: RawFd, mut data: &[u8]) -> Result<()> {
    while !data.is_empty() {
        // SAFETY: `data` is a valid readable slice and `fd` is open.
        let n = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(BrokerError::from_errno(
                err.raw_os_error().unwrap_or(libc::EIO),
                "write",
            ));
        }
        if n == 0 {
            return Err(BrokerError::Closed);
        }
        data = &data[n as usize..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::os::unix::thread::JoinHandleExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    extern "C" fn ignore_signal(_: libc::c_int) {}

    #[test]
    fn futex_wait_timeout_reports_a_signal_without_sa_restart_like_a_timeout() {
        let handler: extern "C" fn(libc::c_int) = ignore_signal;
        // SAFETY: a zeroed `sigaction` with a no-op handler and no `SA_RESTART`.
        let rc = unsafe {
            let mut sa: libc::sigaction = mem::zeroed();
            sa.sa_sigaction = handler as libc::sighandler_t;
            libc::sigaction(libc::SIGUSR2, &sa, ptr::null_mut())
        };
        assert_eq!(rc, 0);
        let word = Arc::new(AtomicU32::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let (w, d) = (Arc::clone(&word), Arc::clone(&done));
        let waiter = std::thread::spawn(move || {
            let woke = futex_wait_timeout(&w, 0, Duration::from_secs(60));
            d.store(true, Ordering::Release);
            woke
        });
        // std's id is a `u64`; musl's `pthread_t` is a pointer.
        let id = waiter.as_pthread_t() as usize as libc::pthread_t;
        // Kick until one signal lands inside the wait; the thread is alive until `join`.
        while !done.load(Ordering::Acquire) {
            // SAFETY: `waiter` has not been joined, so `id` is still valid; it may have
            // finished between the `done` check and here (`ESRCH`).
            let rc = unsafe { libc::pthread_kill(id, libc::SIGUSR2) };
            assert!(matches!(rc, 0 | libc::ESRCH), "pthread_kill: {rc}");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !waiter.join().unwrap(),
            "an interrupted wait must count as not woken"
        );
    }

    /// Runs `work` on a thread and, until it ends, tries about every 5 ms to send that thread
    /// `SIGUSR2`, handled without `SA_RESTART`. Nothing records whether or where a signal landed.
    fn kicked<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let handler: extern "C" fn(libc::c_int) = ignore_signal;
        // SAFETY: a zeroed `sigaction` with a no-op handler and no `SA_RESTART`.
        let rc = unsafe {
            let mut sa: libc::sigaction = mem::zeroed();
            sa.sa_sigaction = handler as libc::sighandler_t;
            libc::sigaction(libc::SIGUSR2, &sa, ptr::null_mut())
        };
        assert_eq!(rc, 0);
        let worker = std::thread::spawn(work);
        let id = worker.as_pthread_t() as usize as libc::pthread_t;
        while !worker.is_finished() {
            // SAFETY: `worker` has not been joined, so `id` is still valid; it may have
            // finished between the check and here (`ESRCH`).
            let rc = unsafe { libc::pthread_kill(id, libc::SIGUSR2) };
            assert!(matches!(rc, 0 | libc::ESRCH), "pthread_kill: {rc}");
            std::thread::sleep(Duration::from_millis(5));
        }
        worker.join().unwrap()
    }

    #[test]
    fn a_bounded_send_survives_signals_and_partial_writes() {
        let (a, b) = UnixStream::pair().unwrap();
        let memfd = create_memfd("bounded", 4096).unwrap();
        let identity = fstat_identity(memfd.as_raw_fd()).unwrap();
        // 1 MiB, more than Linux's send buffer unless the host raised it, so that the frame may go
        // out in parts. The test does not check that it did.
        let payload: Vec<u8> = (0..1 << 20).map(|i| i as u8).collect();
        let len = 8 + payload.len();
        let (sending, send_begins) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            // Reading starts at least 50 ms after the sender announces its send.
            send_begins.recv().unwrap();
            std::thread::sleep(Duration::from_millis(50));
            let (mut got, mut fds) = (Vec::new(), Vec::new());
            let mut buf = [0u8; 4096];
            while got.len() < len {
                let n = recv_with_fds(b.as_raw_fd(), &mut buf, &mut fds).unwrap();
                assert_ne!(n, 0, "the sender closed early");
                got.extend_from_slice(&buf[..n]);
            }
            (got, fds)
        });
        let expect = payload.clone();
        let sent = kicked(move || {
            let within = Some(Duration::from_secs(60));
            sending.send(()).unwrap();
            send_with_fds(
                a.as_raw_fd(),
                b"abcdefgh",
                &payload,
                &[memfd.as_raw_fd()],
                within,
            )
        });
        assert_eq!(sent, Ok(()));
        let (got, fds) = reader.join().unwrap();
        assert_eq!(&got[..8], b"abcdefgh");
        assert!(got[8..] == expect[..]);
        assert_eq!(fds.len(), 1);
        assert_eq!(fstat_identity(fds[0].as_raw_fd()).unwrap(), identity);
    }

    #[test]
    fn a_bounded_send_to_a_full_socket_fails_at_its_bound_and_not_at_a_signal() {
        let (a, _unread) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        loop {
            match io::Write::write(&mut &a, &[0u8; 4096]) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("filling the socket: {e}"),
            }
        }
        a.set_nonblocking(false).unwrap();
        let bound = Duration::from_millis(300);
        let (result, took) = kicked(move || {
            let start = Instant::now();
            let result = send_with_fds(a.as_raw_fd(), b"abcdefgh", &[], &[], Some(bound));
            (result, start.elapsed())
        });
        assert!(
            matches!(
                result,
                Err(BrokerError::Os {
                    errno: libc::ETIMEDOUT,
                    ..
                })
            ),
            "{result:?}"
        );
        assert!(took >= bound && took < Duration::from_secs(30), "{took:?}");
    }
}
