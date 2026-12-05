//! Priority outbound queue for frames sent from the monitor supervisor to `rvisor-vivid-agent`.
//!
//! High-priority control frames (`NotifyMaintenance`, `ExecKill`, `FsWriteAbort`, `FsWatchClose`)
//! always drain ahead of queued bulk/normal frames (`FsWriteChunk`, `FsRequest`, `Exec*`), so
//! bulk filesystem transfers cannot head-of-line block urgent control signals.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use rvisor_protocol::RuntimeControlMessage as Msg;

use crate::output::lock_unpoison;

const MAX_HIGH_QUEUE: usize = 256;
const MAX_NORMAL_QUEUE: usize = 512;

/// Scheduling priority for an outbound frame to the guest agent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Priority {
    /// Urgent control frames (`NotifyMaintenance`, `ExecKill`, `FsWriteAbort`, `FsWatchClose`).
    High,
    /// Standard and bulk frames (`Exec*`, `FsRequest`, `FsWriteChunk`).
    Normal,
}

/// One framed message queued for the `vivid-agent-write` thread.
pub(super) struct OutboundFrame {
    pub id: u64,
    pub deadline: Option<Instant>,
    pub msg: Msg,
}

/// Reason [`OutboundSender::push`] could not enqueue a frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PushError {
    Closed,
    Full,
}

struct QueueState {
    high: VecDeque<OutboundFrame>,
    normal: VecDeque<OutboundFrame>,
    closed: bool,
}

struct QueueInner {
    state: Mutex<QueueState>,
    ready: Condvar,
}

/// Non-blocking producer end held by [`super::mux::GuestMux`] on the supervisor thread.
pub(super) struct OutboundSender {
    inner: Arc<QueueInner>,
}

/// Blocking consumer end held by the `vivid-agent-write` thread.
pub(super) struct OutboundReceiver {
    inner: Arc<QueueInner>,
}

pub(super) fn outbound_channel() -> (OutboundSender, OutboundReceiver) {
    let inner = Arc::new(QueueInner {
        state: Mutex::new(QueueState {
            high: VecDeque::new(),
            normal: VecDeque::new(),
            closed: false,
        }),
        ready: Condvar::new(),
    });
    (
        OutboundSender {
            inner: Arc::clone(&inner),
        },
        OutboundReceiver { inner },
    )
}

impl OutboundSender {
    /// Enqueue `frame` without blocking. Returns [`PushError::Closed`] if the writer has exited
    /// or [`PushError::Full`] if the target lane is at capacity.
    pub fn push(&self, priority: Priority, frame: OutboundFrame) -> Result<(), PushError> {
        let mut state = lock_unpoison(&self.inner.state);
        if state.closed {
            return Err(PushError::Closed);
        }
        match priority {
            Priority::High => {
                if state.high.len() >= MAX_HIGH_QUEUE {
                    return Err(PushError::Full);
                }
                state.high.push_back(frame);
            }
            Priority::Normal => {
                if state.normal.len() >= MAX_NORMAL_QUEUE {
                    return Err(PushError::Full);
                }
                state.normal.push_back(frame);
            }
        }
        self.inner.ready.notify_one();
        Ok(())
    }

    pub fn close(&self) {
        let mut state = lock_unpoison(&self.inner.state);
        state.closed = true;
        self.inner.ready.notify_all();
    }
}

impl Drop for OutboundSender {
    fn drop(&mut self) {
        self.close();
    }
}

impl OutboundReceiver {
    /// Wait for the next frame, always draining [`Priority::High`] before [`Priority::Normal`].
    /// Returns `None` once closed and both lanes are empty.
    pub fn recv(&self) -> Option<OutboundFrame> {
        let mut state = lock_unpoison(&self.inner.state);
        loop {
            if let Some(frame) = state.high.pop_front() {
                return Some(frame);
            }
            if let Some(frame) = state.normal.pop_front() {
                return Some(frame);
            }
            if state.closed {
                return None;
            }
            state = self
                .inner
                .ready
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Close the queue from the writer side (e.g. after a socket write error) so subsequent
    /// supervisor pushes fail immediately.
    pub fn close(&self) {
        let mut state = lock_unpoison(&self.inner.state);
        state.closed = true;
        state.high.clear();
        state.normal.clear();
        self.inner.ready.notify_all();
    }
}
