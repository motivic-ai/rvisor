//! Safe blocking Linux `poll(2)` wrapper for waiting on multiple descriptors.

use core::ffi::{c_int, c_short, c_ulong};
use std::os::fd::BorrowedFd;

use rvisor_kernel_core::PlatformError;

use super::sys::{EINTR, errno_to_platform_error, last_errno};

/// Descriptor is ready to read (`POLLIN`).
pub const POLLIN: i16 = crate::sys::POLLIN;
/// Descriptor is ready to write without blocking (`POLLOUT`).
pub const POLLOUT: i16 = crate::sys::POLLOUT;
/// Error condition on the descriptor (`POLLERR`, returned in `revents`).
pub const POLLERR: i16 = crate::sys::POLLERR;
/// Hang up on the descriptor (`POLLHUP`, returned in `revents`).
pub const POLLHUP: i16 = crate::sys::POLLHUP;
/// Invalid descriptor (`POLLNVAL`, returned in `revents`).
pub const POLLNVAL: i16 = crate::sys::POLLNVAL;

#[repr(C)]
struct RawPollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

/// One borrowed file descriptor and its requested and returned readiness masks for [`poll_fds`].
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PollFd<'a> {
    fd: BorrowedFd<'a>,
    events: i16,
    revents: i16,
}

const _: () = {
    assert!(core::mem::size_of::<RawPollFd>() == 8);
    assert!(core::mem::size_of::<PollFd<'_>>() == core::mem::size_of::<RawPollFd>());
    assert!(core::mem::align_of::<PollFd<'_>>() == core::mem::align_of::<RawPollFd>());
};

impl<'a> PollFd<'a> {
    /// Creates a poll entry watching `fd` for `events`.
    #[inline]
    pub fn new(fd: BorrowedFd<'a>, events: i16) -> Self {
        Self {
            fd,
            events,
            revents: 0,
        }
    }

    /// Returns the readiness bitmask filled in by [`poll_fds`].
    #[inline]
    pub fn revents(&self) -> i16 {
        self.revents
    }
}

unsafe extern "C" {
    fn poll(fds: *mut RawPollFd, nfds: c_ulong, timeout: c_int) -> c_int;
}

/// Blocks until at least one entry in `fds` is ready, retrying on `EINTR`.
///
/// Refuses an empty slice with [`PlatformError::InvalidArgument`]. Returns the count of entries
/// with non-zero [`PollFd::revents`].
pub fn poll_fds(fds: &mut [PollFd<'_>]) -> Result<usize, PlatformError> {
    if fds.is_empty() {
        return Err(PlatformError::InvalidArgument);
    }
    let nfds = c_ulong::try_from(fds.len()).map_err(|_| PlatformError::InvalidArgument)?;
    for entry in fds.iter_mut() {
        entry.revents = 0;
    }
    loop {
        // SAFETY: `PollFd` is `#[repr(C)]` with the exact size and alignment of `struct pollfd`
        // (`RawPollFd`), every `BorrowedFd` remains valid for the call, and `fds` has `nfds`
        // writable elements, of which the kernel writes only `revents`, never a descriptor.
        let rc = unsafe { poll(fds.as_mut_ptr().cast::<RawPollFd>(), nfds, -1) };
        if rc >= 0 {
            return Ok(rc as usize);
        }
        let err = last_errno();
        if err == EINTR {
            continue;
        }
        return Err(errno_to_platform_error(err));
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::kvm::EventFd;

    #[test]
    fn poll_fds_rejects_empty_slice() {
        assert_eq!(poll_fds(&mut []), Err(PlatformError::InvalidArgument));
    }

    #[test]
    fn poll_fds_reports_ready_eventfd_and_unix_socket() {
        let ev = EventFd::new().expect("EventFd::new");
        let (mut a, b) = UnixStream::pair().expect("UnixStream::pair");
        a.write_all(b"hi").expect("write");
        ev.signal().expect("signal");

        let mut entries = [
            PollFd::new(ev.as_fd(), POLLIN),
            PollFd::new(b.as_fd(), POLLIN | POLLOUT),
        ];
        let ready = poll_fds(&mut entries).expect("poll_fds");
        assert_eq!(ready, 2);
        assert_ne!(entries[0].revents() & POLLIN, 0);
        assert_ne!(entries[1].revents() & POLLIN, 0);
        assert_ne!(entries[1].revents() & POLLOUT, 0);
    }

    #[test]
    fn poll_fds_wakes_on_peer_close_and_other_thread_signal() {
        struct JoinGuard {
            ev: Arc<EventFd>,
            handle: Option<thread::JoinHandle<()>>,
        }
        impl Drop for JoinGuard {
            fn drop(&mut self) {
                let _ = self.ev.signal();
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }

        let ev = Arc::new(EventFd::new().expect("EventFd::new"));
        let (a, b) = UnixStream::pair().expect("UnixStream::pair");
        let (entered_tx, entered_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();

        let ev_t = Arc::clone(&ev);
        let h = thread::spawn(move || {
            let mut entries = [
                PollFd::new(ev_t.as_fd(), POLLIN),
                PollFd::new(b.as_fd(), POLLIN),
            ];
            let _ = entered_tx.send(());
            let res =
                poll_fds(&mut entries).map(|n| (n, entries[0].revents(), entries[1].revents()));
            let _ = done_tx.send(res);
        });
        let _guard = JoinGuard {
            ev: Arc::clone(&ev),
            handle: Some(h),
        };

        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker started");
        thread::sleep(Duration::from_millis(20));
        assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

        drop(a);
        let (n, r0, r1) = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("poll woke on peer close")
            .expect("poll ok");
        assert_eq!(n, 1);
        assert_eq!(r0, 0);
        assert_ne!(r1 & (POLLIN | POLLHUP), 0);
    }
}
