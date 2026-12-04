//! Run lifecycle coordination and virtio-mmio device slots for a Vivid machine.

use core::sync::atomic::{AtomicU8, Ordering};
use std::os::fd::OwnedFd;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Instant;

use rvisor_kernel_platform::EventFd;

use crate::agent_channel::AgentSocket;
use crate::console::ConsoleHandle;
use crate::device::Interrupt;
use crate::error::Error;
use crate::mmio::MmioTransport;
use crate::output::lock_unpoison;

use super::MachineExit;

pub(super) struct IrqFdInterrupt {
    pub(super) fd: EventFd,
}

impl Interrupt for IrqFdInterrupt {
    fn signal_used_queue(&self) {
        let _ = self.fd.signal();
    }

    fn signal_config_change(&self) {
        let _ = self.fd.signal();
    }
}

pub(super) struct MmioDeviceSlot {
    pub(super) base: u64,
    pub(super) end: u64,
    pub(super) transport: Mutex<MmioTransport>,
    pub(super) irq: IrqFdInterrupt,
    pub(super) notify: EventFd,
    pub(super) console_handle: Option<ConsoleHandle>,
    pub(super) agent_socket: Option<Arc<AgentSocket>>,
    pub(super) net_rx_wake: Option<OwnedFd>,
}

impl MmioDeviceSlot {
    #[inline]
    pub(super) fn signal_irq(&self) {
        let _ = self.irq.fd.signal();
    }

    #[inline]
    pub(super) fn signal_notify(&self) {
        let _ = self.notify.signal();
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Lifecycle {
    Running = 0,
    Paused = 1,
    Ended = 2,
}

pub(super) enum BeginPause {
    Started,
    AlreadyPaused,
    Ended,
}

struct RunState {
    lifecycle: Lifecycle,
    parked: usize,
    total_threads: usize,
    result: Option<MachineExit>,
}

pub(super) struct RunControl {
    state: AtomicU8,
    lock: Mutex<RunState>,
    cv: Condvar,
}

impl RunControl {
    pub(super) fn new(total_threads: usize) -> Self {
        Self {
            state: AtomicU8::new(Lifecycle::Running as u8),
            lock: Mutex::new(RunState {
                lifecycle: Lifecycle::Running,
                parked: 0,
                total_threads,
                result: None,
            }),
            cv: Condvar::new(),
        }
    }

    #[inline]
    pub(super) fn lifecycle(&self) -> Lifecycle {
        match self.state.load(Ordering::SeqCst) {
            0 => Lifecycle::Running,
            1 => Lifecycle::Paused,
            _ => Lifecycle::Ended,
        }
    }

    pub(super) fn is_paused(&self) -> bool {
        lock_unpoison(&self.lock).lifecycle == Lifecycle::Paused
    }

    pub(super) fn is_fully_parked(&self) -> bool {
        let st = lock_unpoison(&self.lock);
        st.lifecycle == Lifecycle::Paused && st.parked == st.total_threads
    }

    pub(super) fn begin_pause(&self) -> BeginPause {
        let mut st = lock_unpoison(&self.lock);
        match st.lifecycle {
            Lifecycle::Running => {
                st.lifecycle = Lifecycle::Paused;
                self.state.store(Lifecycle::Paused as u8, Ordering::SeqCst);
                BeginPause::Started
            }
            Lifecycle::Paused => BeginPause::AlreadyPaused,
            Lifecycle::Ended => BeginPause::Ended,
        }
    }

    pub(super) fn wait_all_parked(&self) -> Result<(), Error> {
        let mut st = lock_unpoison(&self.lock);
        while st.lifecycle == Lifecycle::Paused && st.parked < st.total_threads {
            st = self.cv.wait(st).unwrap_or_else(PoisonError::into_inner);
        }
        if st.lifecycle == Lifecycle::Ended {
            return Err(Error::MachineEnded);
        }
        Ok(())
    }

    pub(super) fn resume(&self) {
        let mut st = lock_unpoison(&self.lock);
        if st.lifecycle != Lifecycle::Paused {
            return;
        }
        st.lifecycle = Lifecycle::Running;
        self.state.store(Lifecycle::Running as u8, Ordering::SeqCst);
        drop(st);
        self.cv.notify_all();
    }

    // Parks the calling worker thread while `lifecycle == Lifecycle::Paused`.
    // Returns `true` if the worker should continue running, `false` if the machine ended.
    pub(super) fn park_until_resumed_or_ended(&self) -> bool {
        let mut st = lock_unpoison(&self.lock);
        if st.lifecycle == Lifecycle::Ended {
            return false;
        }
        if st.lifecycle != Lifecycle::Paused {
            return true;
        }
        st.parked += 1;
        if st.parked == st.total_threads {
            self.cv.notify_all();
        }
        while st.lifecycle == Lifecycle::Paused {
            st = self.cv.wait(st).unwrap_or_else(PoisonError::into_inner);
        }
        st.parked -= 1;
        st.lifecycle != Lifecycle::Ended
    }

    pub(super) fn request_end(&self, outcome: MachineExit) -> bool {
        let mut st = lock_unpoison(&self.lock);
        if st.lifecycle == Lifecycle::Ended {
            return false;
        }
        st.lifecycle = Lifecycle::Ended;
        st.result = Some(outcome);
        self.state.store(Lifecycle::Ended as u8, Ordering::SeqCst);
        drop(st);
        self.cv.notify_all();
        true
    }

    pub(super) fn wait_exit_result(&self, deadline: Instant) -> Option<MachineExit> {
        let mut st = lock_unpoison(&self.lock);
        loop {
            if let Some(res) = st.result.clone() {
                return Some(res);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (guard, timeout) = self
                .cv
                .wait_timeout(st, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            st = guard;
            if timeout.timed_out() && st.result.is_none() {
                return None;
            }
        }
    }

    pub(super) fn recorded_exit(&self) -> Option<MachineExit> {
        lock_unpoison(&self.lock).result.clone()
    }

    #[cfg(test)]
    pub(super) fn all_parked(&self) -> bool {
        let st = lock_unpoison(&self.lock);
        st.parked == st.total_threads
    }
}
