//! Edge-triggered `epoll` poll readiness monitor with persistent latching across upgrades.
//!
//! Host device poll readiness (e.g., GPU device event FDs) is edge-triggered and would be
//! lost if an event arrived while an old warden is handing over to a standby warden.
//! [`PollMonitor`] monitors armed broker FDs continuously on a dedicated `epoll` thread
//! and latches observed readiness bits until the `Active` warden calls `TakePollLatch`.
//!
//! Each registration carries a unique monotonic `u64` generation token stored in
//! `epoll_event.u64` (`token -> BrokerFd`) so a late `epoll` event from a closed descriptor
//! can never ABA-latch onto a newly opened descriptor that reused the same OS FD number.
//!
//! Whenever a latch is set, one byte goes to the `Active` warden's notification pipe
//! ([`PollMonitor::set_notifier`]) so a warden thread blocked reading it wakes its guest
//! waiters, which then `TakePollLatch`. The latch is set before the byte is written, so a
//! waiter that registers, then takes, then sleeps never misses an event.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::error::{BrokerError, Result};
use crate::protocol::{BrokerFd, PollLatchResult};
use crate::sys;

/// Reserved `epoll_event.u64` token for the shutdown `eventfd`.
const WAKEUP_TOKEN: u64 = 0;

/// Supported POSIX `POLL*` bitmask accepted by `ArmPoll`.
const ALLOWED_POLL_MASK: u32 =
    (libc::POLLIN | libc::POLLPRI | libc::POLLOUT | libc::POLLERR | libc::POLLHUP) as u32;

struct PollEntry {
    token: u64,
    armed_events: u32,
    latched_events: u32,
    latch_count: u64,
}

struct PollState {
    next_token: u64,
    entries: HashMap<BrokerFd, PollEntry>,
    token_to_fd: HashMap<u64, BrokerFd>,
}

/// Write end of the `Active` warden's notification pipe, if it asked for one.
type NotifierSlot = Mutex<Option<Arc<OwnedFd>>>;

fn notify(slot: &NotifierSlot) {
    if let Some(pipe) = slot.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        sys::signal_pipe(pipe.as_raw_fd());
    }
}

/// Dedicated `epoll` monitor that latches edge-triggered readiness for armed broker FDs.
pub struct PollMonitor {
    epfd: OwnedFd,
    wakeup_fd: OwnedFd,
    shutdown: Arc<AtomicBool>,
    state: Arc<Mutex<PollState>>,
    notifier: Arc<NotifierSlot>,
    thread: Option<JoinHandle<()>>,
}

impl PollMonitor {
    /// Spawns a new `PollMonitor` background thread.
    pub fn start() -> Result<Self> {
        let epfd = sys::epoll_create()?;
        let wakeup_fd = sys::create_eventfd()?;
        sys::epoll_ctl(
            epfd.as_raw_fd(),
            libc::EPOLL_CTL_ADD,
            wakeup_fd.as_raw_fd(),
            libc::EPOLLIN as u32,
            WAKEUP_TOKEN,
        )?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(PollState {
            next_token: 1,
            entries: HashMap::new(),
            token_to_fd: HashMap::new(),
        }));

        let notifier = Arc::new(Mutex::new(None));
        let ep_raw = epfd.as_raw_fd();
        let stop_bg = Arc::clone(&shutdown);
        let state_bg = Arc::clone(&state);
        let notifier_bg = Arc::clone(&notifier);

        let handle = thread::Builder::new()
            .name("gpuio-poll".into())
            .spawn(move || {
                let mut events = [libc::epoll_event { events: 0, u64: 0 }; 32];
                while !stop_bg.load(Ordering::Acquire) {
                    let count = match sys::epoll_wait(ep_raw, &mut events, -1) {
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let mut latched = false;
                    let mut guard = state_bg.lock().unwrap_or_else(|e| e.into_inner());
                    for ev in &events[..count] {
                        let token = ev.u64;
                        if token == WAKEUP_TOKEN {
                            continue;
                        }
                        let poll_bits = epoll_to_poll_bits(ev.events);
                        if poll_bits != 0
                            && let Some(&bfd) = guard.token_to_fd.get(&token)
                            && let Some(entry) = guard.entries.get_mut(&bfd)
                            && entry.token == token
                        {
                            entry.latched_events |= poll_bits;
                            entry.latch_count = entry.latch_count.saturating_add(1);
                            latched = true;
                        }
                    }
                    drop(guard);
                    if latched {
                        notify(&notifier_bg);
                    }
                }
            })
            .map_err(|e| BrokerError::Internal(format!("failed to spawn poll thread: {e}")))?;

        Ok(Self {
            epfd,
            wakeup_fd,
            shutdown,
            state,
            notifier,
            thread: Some(handle),
        })
    }

    /// Routes latch notifications to `pipe` (the new `Active` warden's, or nobody for `None`)
    /// and signals it once so it re-checks latches set before it took over.
    pub fn set_notifier(&self, pipe: Option<Arc<OwnedFd>>) {
        *self.notifier.lock().unwrap_or_else(|e| e.into_inner()) = pipe;
        notify(&self.notifier);
    }

    /// Stops notifying `pipe` if it is the current target (its connection is ending).
    pub fn clear_notifier(&self, pipe: &Arc<OwnedFd>) {
        let mut slot = self.notifier.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, pipe)) {
            *slot = None;
        }
    }

    /// Arms (or re-arms) edge-triggered monitoring for `bfd` (`raw_fd`) on `events`.
    pub fn arm(&self, bfd: BrokerFd, raw_fd: RawFd, events: u32) -> Result<()> {
        if events == 0 || (events & !ALLOWED_POLL_MASK) != 0 {
            return Err(BrokerError::InvalidArgument(format!(
                "invalid poll event mask {events:#x}"
            )));
        }

        let ep_mask = poll_to_epoll_bits(events) | (libc::EPOLLET as u32);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(existing) = guard.entries.get(&bfd) {
            let token = existing.token;
            sys::epoll_ctl(
                self.epfd.as_raw_fd(),
                libc::EPOLL_CTL_MOD,
                raw_fd,
                ep_mask,
                token,
            )?;
            if let Some(entry) = guard.entries.get_mut(&bfd) {
                entry.armed_events = events;
            }
            return Ok(());
        }

        let token = guard.next_token;
        guard.next_token = guard.next_token.checked_add(1).unwrap_or(1);
        sys::epoll_ctl(
            self.epfd.as_raw_fd(),
            libc::EPOLL_CTL_ADD,
            raw_fd,
            ep_mask,
            token,
        )?;

        guard.token_to_fd.insert(token, bfd);
        guard.entries.insert(
            bfd,
            PollEntry {
                token,
                armed_events: events,
                latched_events: 0,
                latch_count: 0,
            },
        );
        Ok(())
    }

    /// Atomically takes and clears latched readiness events for `bfd`.
    ///
    /// If no events were latched yet by the background `epoll` thread, performs an
    /// immediate non-blocking `poll(fd, 0)` probe so readiness that arrived just before
    /// `TakePollLatch` is observed without scheduling-delay races.
    pub fn take_latch(&self, bfd: BrokerFd, raw_fd: RawFd) -> Result<PollLatchResult> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.entries.get_mut(&bfd) else {
            return Ok(PollLatchResult {
                events: 0,
                latch_count: 0,
            });
        };

        let mut latched = entry.latched_events;
        entry.latched_events = 0;

        if latched == 0 {
            let revents = sys::poll_once_nonblocking(raw_fd, entry.armed_events as i16)?;
            let mask =
                (revents as u32) & (entry.armed_events | (libc::POLLERR | libc::POLLHUP) as u32);
            if mask != 0 {
                latched = mask;
                entry.latch_count = entry.latch_count.saturating_add(1);
            }
        }

        Ok(PollLatchResult {
            events: latched,
            latch_count: entry.latch_count,
        })
    }

    /// Read-only peek of `(armed_events, latched_events)` for `GetState` inspection.
    /// Does not consume or clear the latch.
    pub fn peek(&self, bfd: BrokerFd) -> (u32, u32) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match guard.entries.get(&bfd) {
            Some(e) => (e.armed_events, e.latched_events),
            None => (0, 0),
        }
    }

    /// Removes `bfd` from `epoll` monitoring before its host FD is closed.
    pub fn remove(&self, bfd: BrokerFd, raw_fd: RawFd) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.entries.remove(&bfd) {
            guard.token_to_fd.remove(&entry.token);
            let _ = sys::epoll_ctl(self.epfd.as_raw_fd(), libc::EPOLL_CTL_DEL, raw_fd, 0, 0);
        }
    }
}

impl Drop for PollMonitor {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        sys::signal_eventfd(self.wakeup_fd.as_raw_fd());
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn poll_to_epoll_bits(poll_bits: u32) -> u32 {
    let mut out = 0u32;
    if (poll_bits & libc::POLLIN as u32) != 0 {
        out |= libc::EPOLLIN as u32;
    }
    if (poll_bits & libc::POLLPRI as u32) != 0 {
        out |= libc::EPOLLPRI as u32;
    }
    if (poll_bits & libc::POLLOUT as u32) != 0 {
        out |= libc::EPOLLOUT as u32;
    }
    out
}

fn epoll_to_poll_bits(ep_bits: u32) -> u32 {
    let mut out = 0u32;
    if (ep_bits & libc::EPOLLIN as u32) != 0 {
        out |= libc::POLLIN as u32;
    }
    if (ep_bits & libc::EPOLLPRI as u32) != 0 {
        out |= libc::POLLPRI as u32;
    }
    if (ep_bits & libc::EPOLLOUT as u32) != 0 {
        out |= libc::POLLOUT as u32;
    }
    if (ep_bits & libc::EPOLLERR as u32) != 0 {
        out |= libc::POLLERR as u32;
    }
    if (ep_bits & libc::EPOLLHUP as u32) != 0 {
        out |= libc::POLLHUP as u32;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn poll_monitor_latches_edge_event_even_after_drain() {
        let monitor = PollMonitor::start().unwrap();
        let efd = sys::create_eventfd().unwrap();
        let bfd = BrokerFd(efd.as_raw_fd() as u32);

        monitor
            .arm(bfd, efd.as_raw_fd(), libc::POLLIN as u32)
            .unwrap();
        assert_eq!(monitor.peek(bfd), (libc::POLLIN as u32, 0));

        // Trigger readability on eventfd and wait briefly for epoll thread to latch.
        sys::signal_eventfd(efd.as_raw_fd());
        for _ in 0..50 {
            if monitor.peek(bfd).1 != 0 {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert_ne!(monitor.peek(bfd).1 & libc::POLLIN as u32, 0);

        // Drain the eventfd so non-latched poll() would now return 0; the latch must retain it!
        let mut val = 0u64;
        // SAFETY: `val` is an 8-byte aligned stack buffer matching `eventfd` read contract.
        unsafe {
            let _ = libc::read(efd.as_raw_fd(), (&mut val as *mut u64).cast(), 8);
        }

        let taken = monitor.take_latch(bfd, efd.as_raw_fd()).unwrap();
        assert_ne!(taken.events & libc::POLLIN as u32, 0);
        assert!(taken.latch_count >= 1);

        // Subsequent take after consuming must be empty.
        let again = monitor.take_latch(bfd, efd.as_raw_fd()).unwrap();
        assert_eq!(again.events, 0);

        monitor.remove(bfd, efd.as_raw_fd());
    }

    #[test]
    fn generation_token_ignores_stale_removed_fd_token() {
        let monitor = PollMonitor::start().unwrap();
        let efd1 = sys::create_eventfd().unwrap();
        let bfd = BrokerFd(efd1.as_raw_fd() as u32);
        monitor
            .arm(bfd, efd1.as_raw_fd(), libc::POLLIN as u32)
            .unwrap();

        let old_token = monitor
            .state
            .lock()
            .unwrap()
            .entries
            .get(&bfd)
            .unwrap()
            .token;
        monitor.remove(bfd, efd1.as_raw_fd());

        // Re-arm the same BrokerFd number and verify it gets a strictly distinct token.
        let efd2 = sys::create_eventfd().unwrap();
        monitor
            .arm(bfd, efd2.as_raw_fd(), libc::POLLIN as u32)
            .unwrap();
        let new_token = monitor
            .state
            .lock()
            .unwrap()
            .entries
            .get(&bfd)
            .unwrap()
            .token;
        assert_ne!(old_token, new_token);
        assert!(
            !monitor
                .state
                .lock()
                .unwrap()
                .token_to_fd
                .contains_key(&old_token)
        );
        monitor.remove(bfd, efd2.as_raw_fd());
    }
}
