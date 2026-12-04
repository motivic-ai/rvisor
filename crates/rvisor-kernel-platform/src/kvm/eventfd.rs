//! Safe blocking Linux `eventfd(2)` descriptor wrapper for KVM `irqfd` / `ioeventfd`.

use core::ffi::{c_int, c_uint};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

use rvisor_kernel_core::PlatformError;

use super::sys::{EIO, errno_to_platform_error, last_errno};

// `EFD_CLOEXEC` equals `O_CLOEXEC` (`0o2000000`) on Linux x86-64 and aarch64.
const EFD_CLOEXEC: c_int = crate::sys::EFD_CLOEXEC as c_int;

unsafe extern "C" {
    fn eventfd(initval: c_uint, flags: c_int) -> c_int;
}

/// Owned blocking Linux `eventfd(2)` descriptor created with `EFD_CLOEXEC`.
pub struct EventFd {
    fd: OwnedFd,
}

const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<EventFd>;
};

impl EventFd {
    /// Creates a new blocking eventfd initialized to zero with `EFD_CLOEXEC`.
    pub fn new() -> Result<Self, PlatformError> {
        // SAFETY: `eventfd(2)` takes integer arguments only and returns a new file descriptor
        // or `-1` on error.
        let raw = unsafe { eventfd(0, EFD_CLOEXEC) };
        if raw < 0 {
            return Err(errno_to_platform_error(last_errno()));
        }
        // SAFETY: `eventfd(2)` succeeded and returned a fresh, unowned file descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        Ok(Self { fd })
    }

    /// Adds one to the eventfd counter, waking any blocked reader or registered `irqfd`.
    pub fn signal(&self) -> Result<(), PlatformError> {
        let one = 1u64.to_ne_bytes();
        crate::sys::write_all(self.fd.as_raw_fd(), &one).map_err(errno_to_platform_error)
    }

    /// Blocks until the eventfd counter is non-zero, clears it, and returns the count.
    ///
    /// Retries automatically on `EINTR`.
    pub fn wait(&self) -> Result<u64, PlatformError> {
        let mut buf = [0u8; 8];
        let n = crate::sys::read(self.fd.as_raw_fd(), &mut buf).map_err(errno_to_platform_error)?;
        if n != buf.len() {
            return Err(PlatformError::Backend(EIO));
        }
        Ok(u64::from_ne_bytes(buf))
    }
}

impl AsFd for EventFd {
    #[inline]
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::Duration;

    use super::*;

    struct JoinOnDrop {
        ev: Arc<EventFd>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl Drop for JoinOnDrop {
        fn drop(&mut self) {
            let _ = self.ev.signal();
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn signal_then_wait_returns_count() {
        let ev = EventFd::new().expect("EventFd::new");
        ev.signal().expect("signal");
        assert_eq!(ev.wait(), Ok(1));
    }

    #[test]
    fn two_signals_coalesce() {
        let ev = EventFd::new().expect("EventFd::new");
        ev.signal().expect("signal 1");
        ev.signal().expect("signal 2");
        assert_eq!(ev.wait(), Ok(2));
    }

    #[test]
    fn blocked_wait_returns_after_signal_from_other_thread() {
        let ev = Arc::new(EventFd::new().expect("EventFd::new"));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();

        let waiter_ev = Arc::clone(&ev);
        let handle = thread::spawn(move || {
            let _ = entered_tx.send(());
            let res = waiter_ev.wait();
            let _ = result_tx.send(res);
        });
        let _guard = JoinOnDrop {
            ev: Arc::clone(&ev),
            handle: Some(handle),
        };

        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("waiter thread started");
        // Give the waiter thread a moment to block inside `read(2)`.
        thread::sleep(Duration::from_millis(20));
        assert!(
            matches!(result_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "wait should still be blocked before signal"
        );

        ev.signal().expect("signal");
        let count = result_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("waiter should return after signal")
            .expect("wait result");
        assert_eq!(count, 1);
    }
}
