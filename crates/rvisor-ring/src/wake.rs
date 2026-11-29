//! Non-blocking wakeup notification primitives (`eventfd` on Linux, pipe fallback on other Unix).
//!
//! Provides:
//! - [`EventFd`]: standalone wakeup event usable directly or multiplexed with `poll`/`epoll`.
//! - Internal `(WakeSender, WakeReceiver)` halves passed across processes via `SCM_RIGHTS` so
//!   shared-memory rings use the exact same fd count and wire layout on Linux and macOS.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use crate::error::RingError;

/// Standalone cross-thread / cross-process wakeup event backed by `eventfd(2)` on Linux and a
/// non-blocking pipe on non-Linux Unix targets.
#[derive(Debug)]
pub struct EventFd {
    #[cfg(target_os = "linux")]
    fd: OwnedFd,
    #[cfg(not(target_os = "linux"))]
    read_fd: OwnedFd,
    #[cfg(not(target_os = "linux"))]
    write_fd: OwnedFd,
}

impl EventFd {
    /// Creates a new non-blocking, close-on-exec wakeup event.
    pub fn new() -> Result<Self, RingError> {
        #[cfg(target_os = "linux")]
        {
            let fd = create_linux_eventfd()?;
            Ok(Self { fd })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let (read_fd, write_fd) = create_nonblock_pipe()?;
            Ok(Self { read_fd, write_fd })
        }
    }

    /// Signals the wakeup event, waking any waiter in `wait()` or external `poll`/`epoll`.
    pub fn signal(&self) -> Result<(), RingError> {
        #[cfg(target_os = "linux")]
        {
            signal_fd(self.fd.as_fd())
        }
        #[cfg(not(target_os = "linux"))]
        {
            signal_fd(self.write_fd.as_fd())
        }
    }

    /// Drains any pending wakeup counter/bytes without blocking.
    pub fn drain(&self) -> Result<(), RingError> {
        #[cfg(target_os = "linux")]
        {
            drain_fd(self.fd.as_fd())
        }
        #[cfg(not(target_os = "linux"))]
        {
            drain_fd(self.read_fd.as_fd())
        }
    }

    /// Waits in `poll(2)` until the event becomes readable or `timeout` elapses.
    ///
    /// Returns `Ok(true)` if woken (draining pending notifications), or `Ok(false)` on timeout.
    pub fn wait(&self, timeout: Option<Duration>) -> Result<bool, RingError> {
        #[cfg(target_os = "linux")]
        let fd = self.fd.as_fd();
        #[cfg(not(target_os = "linux"))]
        let fd = self.read_fd.as_fd();

        if poll_readable(fd, timeout)? {
            drain_fd(fd)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Returns the pollable raw file descriptor suitable for external `poll`/`epoll` loops.
    pub fn wake_raw_fd(&self) -> RawFd {
        self.as_raw_fd()
    }
}

impl AsFd for EventFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        #[cfg(target_os = "linux")]
        {
            self.fd.as_fd()
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.read_fd.as_fd()
        }
    }
}

impl AsRawFd for EventFd {
    fn as_raw_fd(&self) -> RawFd {
        self.as_fd().as_raw_fd()
    }
}

/// Signaler half of a one-way wakeup channel owned by a ring endpoint.
#[derive(Debug)]
pub(crate) struct WakeSender {
    fd: OwnedFd,
}

/// Waiter half of a one-way wakeup channel owned by a ring endpoint.
#[derive(Debug)]
pub(crate) struct WakeReceiver {
    fd: OwnedFd,
}

/// Creates a paired `(WakeSender, WakeReceiver)` channel.
///
/// On Linux both ends refer to the same `eventfd` kernel object (two dup'd `OwnedFd`s); on
/// non-Linux Unix targets they are the write and read ends of a non-blocking pipe.
pub(crate) fn wake_channel() -> Result<(WakeSender, WakeReceiver), RingError> {
    #[cfg(target_os = "linux")]
    {
        let rx_fd = create_linux_eventfd()?;
        let tx_fd = rx_fd.try_clone().map_err(RingError::Io)?;
        Ok((WakeSender { fd: tx_fd }, WakeReceiver { fd: rx_fd }))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let (read_fd, write_fd) = create_nonblock_pipe()?;
        Ok((WakeSender { fd: write_fd }, WakeReceiver { fd: read_fd }))
    }
}

impl WakeSender {
    /// Wraps a wakeup sender fd received over `SCM_RIGHTS` and ensures `O_NONBLOCK` is set.
    pub(crate) fn from_fd(fd: OwnedFd) -> Result<Self, RingError> {
        ensure_nonblock_and_nosigpipe(fd.as_fd())?;
        Ok(Self { fd })
    }

    pub(crate) fn signal(&self) -> Result<(), RingError> {
        signal_fd(self.fd.as_fd())
    }

    pub(crate) fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    pub(crate) fn into_fd(self) -> OwnedFd {
        self.fd
    }
}

impl WakeReceiver {
    /// Wraps a wakeup receiver fd received over `SCM_RIGHTS` and ensures `O_NONBLOCK` is set.
    pub(crate) fn from_fd(fd: OwnedFd) -> Result<Self, RingError> {
        ensure_nonblock_and_nosigpipe(fd.as_fd())?;
        Ok(Self { fd })
    }

    pub(crate) fn drain(&self) -> Result<(), RingError> {
        drain_fd(self.fd.as_fd())
    }

    /// Like [`poll_readable`], but returns [`RingError::Closed`] once `hangup` (the peer's socket)
    /// reports `POLLHUP`/`POLLERR`, so a peer that died without closing its ring is noticed.
    pub(crate) fn wait(
        &self,
        timeout: Option<Duration>,
        hangup: Option<BorrowedFd<'_>>,
    ) -> Result<bool, RingError> {
        poll_wake(self.fd.as_fd(), hangup, timeout)
    }

    pub(crate) fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    pub(crate) fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub(crate) fn into_fd(self) -> OwnedFd {
        self.fd
    }
}

#[cfg(target_os = "linux")]
fn create_linux_eventfd() -> Result<OwnedFd, RingError> {
    // SAFETY: `eventfd` takes an initial value and flags; `EFD_NONBLOCK | EFD_CLOEXEC` are valid.
    let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if raw < 0 {
        return Err(RingError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `eventfd` succeeded and returned a brand-new owned file descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

#[cfg(not(target_os = "linux"))]
fn create_nonblock_pipe() -> Result<(OwnedFd, OwnedFd), RingError> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid writable 2-element array for `pipe(2)`.
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if rc < 0 {
        return Err(RingError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `pipe` succeeded and initialized `fds[0]` and `fds[1]` as fresh owned fds.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: `pipe` succeeded and initialized `fds[1]` as a fresh owned fd.
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

    set_cloexec(read_fd.as_fd())?;
    set_cloexec(write_fd.as_fd())?;
    ensure_nonblock_and_nosigpipe(read_fd.as_fd())?;
    ensure_nonblock_and_nosigpipe(write_fd.as_fd())?;

    Ok((read_fd, write_fd))
}

#[cfg(not(target_os = "linux"))]
fn set_cloexec(fd: BorrowedFd<'_>) -> Result<(), RingError> {
    // SAFETY: `fd` is valid; `F_GETFD` takes no additional arguments.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
    if flags < 0 {
        return Err(RingError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `fd` is valid; `F_SETFD` takes a `c_int` flag bitmask.
    let rc = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    if rc < 0 {
        return Err(RingError::Io(io::Error::last_os_error()));
    }
    Ok(())
}

fn ensure_nonblock_and_nosigpipe(fd: BorrowedFd<'_>) -> Result<(), RingError> {
    // SAFETY: `fd` is valid; `F_GETFL` takes no additional arguments.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(RingError::Io(io::Error::last_os_error()));
    }
    if (flags & libc::O_NONBLOCK) == 0 {
        // SAFETY: `fd` is valid; `F_SETFL` takes a `c_int` flag bitmask.
        let rc = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
        if rc < 0 {
            return Err(RingError::Io(io::Error::last_os_error()));
        }
    }
    #[cfg(target_os = "macos")]
    {
        // Prevent SIGPIPE if the peer closes the read end of the fallback pipe.
        // Ignore EINVAL in case the fd does not support F_SETNOSIGPIPE.
        // SAFETY: `fd` is valid; `F_SETNOSIGPIPE` takes a `c_int` boolean (1).
        let _ = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETNOSIGPIPE, 1 as libc::c_int) };
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn signal_fd(fd: BorrowedFd<'_>) -> Result<(), RingError> {
    let one: u64 = 1;
    let bytes = one.to_ne_bytes();
    loop {
        // SAFETY: `fd` is a valid non-blocking eventfd and `bytes` is 8 readable bytes.
        let rc = unsafe {
            libc::write(
                fd.as_raw_fd(),
                bytes.as_ptr().cast::<libc::c_void>(),
                bytes.len(),
            )
        };
        if rc >= 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => continue,
            // Counter saturated at u64::MAX - 1: a wakeup is already pending.
            io::ErrorKind::WouldBlock => return Ok(()),
            _ => return Err(RingError::Io(err)),
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn signal_fd(fd: BorrowedFd<'_>) -> Result<(), RingError> {
    let byte = [1u8; 1];
    loop {
        // SAFETY: `fd` is a valid non-blocking pipe write fd and `byte` is 1 readable byte.
        let rc = unsafe {
            libc::write(
                fd.as_raw_fd(),
                byte.as_ptr().cast::<libc::c_void>(),
                byte.len(),
            )
        };
        if rc >= 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => continue,
            // Pipe buffer already full (wakeup pending) or reader already closed.
            io::ErrorKind::WouldBlock | io::ErrorKind::BrokenPipe => return Ok(()),
            _ => return Err(RingError::Io(err)),
        }
    }
}

#[cfg(target_os = "linux")]
fn drain_fd(fd: BorrowedFd<'_>) -> Result<(), RingError> {
    let mut buf = [0u8; 8];
    loop {
        // SAFETY: `fd` is a valid non-blocking eventfd and `buf` is 8 writable bytes.
        let rc = unsafe {
            libc::read(
                fd.as_raw_fd(),
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        if rc >= 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(()),
            _ => return Err(RingError::Io(err)),
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn drain_fd(fd: BorrowedFd<'_>) -> Result<(), RingError> {
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: `fd` is a valid non-blocking pipe read fd and `buf` is 64 writable bytes.
        let rc = unsafe {
            libc::read(
                fd.as_raw_fd(),
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        if rc > 0 {
            if (rc as usize) < buf.len() {
                return Ok(());
            }
            continue;
        }
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(()),
            _ => return Err(RingError::Io(err)),
        }
    }
}

/// Polls `fd` for readability until ready or `timeout` expires.
///
/// Tracks an absolute deadline so `EINTR` retries never reset the caller's timeout.
pub(crate) fn poll_readable(
    fd: BorrowedFd<'_>,
    timeout: Option<Duration>,
) -> Result<bool, RingError> {
    poll_wake(fd, None, timeout)
}

fn poll_wake(
    fd: BorrowedFd<'_>,
    hangup: Option<BorrowedFd<'_>>,
    timeout: Option<Duration>,
) -> Result<bool, RingError> {
    let deadline = timeout.map(|d| Instant::now() + d);

    loop {
        let timeout_ms: libc::c_int = match deadline {
            None => -1,
            Some(dl) => {
                let now = Instant::now();
                if now >= dl {
                    0
                } else {
                    let rem = dl.duration_since(now);
                    // Round sub-millisecond non-zero durations up to 1 ms so poll doesn't spin
                    // with timeout=0 before the deadline actually passes.
                    let ms = rem.as_millis();
                    if ms == 0 && !rem.is_zero() {
                        1
                    } else {
                        ms.min(libc::c_int::MAX as u128) as libc::c_int
                    }
                }
            }
        };

        let mut pfds = [
            libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: hangup.map_or(-1, |h| h.as_raw_fd()),
                events: 0,
                revents: 0,
            },
        ];
        let nfds: libc::nfds_t = if hangup.is_some() { 2 } else { 1 };

        // SAFETY: `pfds` is a valid writable `pollfd` array of at least `nfds` entries.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(RingError::Io(err));
        }
        if rc == 0 {
            if let Some(dl) = deadline
                && Instant::now() < dl
            {
                continue;
            }
            return Ok(false);
        }
        if ((pfds[0].revents | pfds[1].revents) & libc::POLLNVAL) != 0 {
            return Err(RingError::Io(io::Error::from_raw_os_error(libc::EBADF)));
        }
        // Hangup first: a non-Linux pipe wake fd whose last writer died reports POLLHUP forever.
        if pfds[1].revents != 0 {
            return Err(RingError::Closed);
        }
        return Ok(true);
    }
}
