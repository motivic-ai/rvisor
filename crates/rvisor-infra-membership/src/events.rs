//! Lock-brief, non-blocking broadcast event hub for immediate membership push
//! notifications (scheduler shards, worker switches, and edges).

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use rvisor_protocol::{LeaseTerm, WorkerId};

use crate::types::{DepartureReason, MembershipEvent};

/// Maximum queued events retained per subscriber before dropping oldest events
/// so a stalled consumer can never backpressure or OOM the Raft actor thread.
pub const MAX_SUBSCRIBER_QUEUE_LEN: usize = 8192;

/// Error returned by [`EventSubscription::recv_timeout`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum RecvTimeoutError {
    Timeout,
    Closed,
}

struct SubQueue {
    events: VecDeque<MembershipEvent>,
    closed: bool,
    dropped: u64,
}

pub(crate) struct SubChannel {
    queue: Mutex<SubQueue>,
    cv: Condvar,
}

impl SubChannel {
    fn new() -> Self {
        Self {
            queue: Mutex::new(SubQueue {
                events: VecDeque::with_capacity(64),
                closed: false,
                dropped: 0,
            }),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn push(&self, event: MembershipEvent) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return;
        }
        if q.events.len() >= MAX_SUBSCRIBER_QUEUE_LEN {
            q.events.pop_front();
            q.dropped = q.dropped.saturating_add(1);
        }
        q.events.push_back(event);
        self.cv.notify_one();
    }

    pub(crate) fn close(&self) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.closed = true;
        self.cv.notify_all();
    }
}

/// Handle to a live stream of [`MembershipEvent`]s pushed immediately on Raft apply.
pub struct EventSubscription {
    channel: Arc<SubChannel>,
}

impl EventSubscription {
    pub(crate) fn weak_channel(&self) -> Weak<SubChannel> {
        Arc::downgrade(&self.channel)
    }

    /// Block until the next [`MembershipEvent`] arrives, or return `None` if closed.
    pub fn recv(&self) -> Option<MembershipEvent> {
        let mut q = self.channel.queue.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(ev) = q.events.pop_front() {
                return Some(ev);
            }
            if q.closed {
                return None;
            }
            q = self.channel.cv.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Block up to `timeout` (strictly monotonic [`Instant`]) for the next event.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<MembershipEvent, RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        let mut q = self.channel.queue.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(ev) = q.events.pop_front() {
                return Ok(ev);
            }
            if q.closed {
                return Err(RecvTimeoutError::Closed);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(RecvTimeoutError::Timeout);
            }
            let wait = deadline.saturating_duration_since(now);
            let (next_q, _) = self
                .channel
                .cv
                .wait_timeout(q, wait)
                .unwrap_or_else(|e| e.into_inner());
            q = next_q;
        }
    }

    /// Attempt to dequeue an already-queued event without blocking.
    pub fn try_recv(&self) -> Option<MembershipEvent> {
        let mut q = self.channel.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.events.pop_front()
    }

    /// Number of oldest events dropped because this subscriber fell behind
    /// [`MAX_SUBSCRIBER_QUEUE_LEN`].
    pub fn dropped_count(&self) -> u64 {
        let q = self.channel.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.dropped
    }

    /// Close this subscription, waking any thread blocked in `recv`/`recv_timeout`.
    pub fn close(&self) {
        self.channel.close();
    }
}

type DepartureCallback = Arc<dyn Fn(WorkerId, LeaseTerm, DepartureReason) + Send + Sync + 'static>;

struct HubInner {
    subscribers: Vec<Weak<SubChannel>>,
    departure_hooks: Vec<(u64, DepartureCallback)>,
    next_hook_id: u64,
    closed: bool,
}

/// Broadcast hub shared between [`crate::MembershipStateMachine`] and
/// [`crate::MembershipNode`].
pub struct EventHub {
    inner: Mutex<HubInner>,
}

impl Default for EventHub {
    fn default() -> Self {
        Self::new()
    }
}

impl EventHub {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HubInner {
                subscribers: Vec::new(),
                departure_hooks: Vec::new(),
                next_hook_id: 1,
                closed: false,
            }),
        }
    }

    /// Register a new live event subscriber.
    pub fn subscribe(&self) -> EventSubscription {
        let channel = Arc::new(SubChannel::new());
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            channel.close();
        } else {
            guard.subscribers.retain(|w| w.strong_count() > 0);
            guard.subscribers.push(Arc::downgrade(&channel));
        }
        EventSubscription { channel }
    }

    /// Register a lightweight callback invoked whenever [`MembershipEvent::WorkerDeparted`]
    /// is emitted (e.g. switch/edge `on_worker_departed` cache eviction hooks).
    pub fn register_departure_hook<F>(&self, hook: F) -> u64
    where
        F: Fn(WorkerId, LeaseTerm, DepartureReason) + Send + Sync + 'static,
    {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let id = guard.next_hook_id;
        guard.next_hook_id += 1;
        guard.departure_hooks.push((id, Arc::new(hook)));
        id
    }

    /// Unregister a previously registered departure hook by ID.
    pub fn unregister_departure_hook(&self, hook_id: u64) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = guard.departure_hooks.len();
        guard.departure_hooks.retain(|(id, _)| *id != hook_id);
        guard.departure_hooks.len() != before
    }

    /// Publish `event` immediately to every active subscriber without blocking.
    pub fn publish(&self, event: MembershipEvent) {
        let (live_subs, hooks) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                return;
            }
            let mut live = Vec::with_capacity(guard.subscribers.len());
            guard.subscribers.retain(|w| {
                if let Some(arc) = w.upgrade() {
                    live.push(arc);
                    true
                } else {
                    false
                }
            });
            let hooks = if matches!(event, MembershipEvent::WorkerDeparted { .. }) {
                guard
                    .departure_hooks
                    .iter()
                    .map(|(_, cb)| Arc::clone(cb))
                    .collect()
            } else {
                Vec::new()
            };
            (live, hooks)
        };

        if let MembershipEvent::WorkerDeparted {
            worker_id,
            lease_term,
            reason,
        } = &event
        {
            for hook in hooks {
                hook(*worker_id, *lease_term, *reason);
            }
        }

        for sub in live_subs {
            sub.push(event.clone());
        }
    }

    /// Number of currently active subscribers.
    pub fn subscriber_count(&self) -> usize {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.subscribers.retain(|w| w.strong_count() > 0);
        guard.subscribers.len()
    }

    /// Close all active subscriptions and prevent future deliveries.
    pub fn close_all(&self) {
        let live_subs = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
            guard.departure_hooks.clear();
            let mut live = Vec::with_capacity(guard.subscribers.len());
            for w in guard.subscribers.drain(..) {
                if let Some(arc) = w.upgrade() {
                    live.push(arc);
                }
            }
            live
        };
        for sub in live_subs {
            sub.close();
        }
    }
}
