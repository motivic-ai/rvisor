//! Lock-brief, non-blocking broadcast event hub for immediate membership push
//! notifications (scheduler shards, worker switches, and edges).

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use rvisor_protocol::{LeaseTerm, WorkerId};

use crate::types::{DepartureReason, MembershipEvent};

/// Default maximum queued events retained per subscriber before dropping oldest
/// events so a stalled consumer can never backpressure or OOM the Raft actor thread.
pub const MAX_SUBSCRIBER_QUEUE_LEN: usize = 8192;

/// Error returned by [`EventSubscription::recv_timeout`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum RecvTimeoutError {
    Timeout,
    Closed,
}

/// Error returned by [`EventSubscription::recv_sequenced_timeout`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum RecvSequencedError {
    Timeout,
    Closed,
    Lagged(u64),
}

struct SubQueue {
    events: VecDeque<(u64, MembershipEvent)>,
    capacity: usize,
    closed: bool,
    dropped: u64,
}

pub(crate) struct SubChannel {
    queue: Mutex<SubQueue>,
    cv: Condvar,
}

impl SubChannel {
    fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            queue: Mutex::new(SubQueue {
                events: VecDeque::with_capacity(cap.min(64)),
                capacity: cap,
                closed: false,
                dropped: 0,
            }),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn push(&self, seq: u64, event: MembershipEvent) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return;
        }
        if q.events.len() >= q.capacity {
            q.events.pop_front();
            q.dropped = q.dropped.saturating_add(1);
        }
        q.events.push_back((seq, event));
        self.cv.notify_one();
    }

    pub(crate) fn push_batch(&self, events: &[(u64, MembershipEvent)]) {
        if events.is_empty() {
            return;
        }
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return;
        }
        for (seq, event) in events {
            if q.events.len() >= q.capacity {
                q.events.pop_front();
                q.dropped = q.dropped.saturating_add(1);
            }
            q.events.push_back((*seq, event.clone()));
        }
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
            if let Some((_, ev)) = q.events.pop_front() {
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
        let deadline = Instant::now().checked_add(timeout);
        let mut q = self.channel.queue.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some((_, ev)) = q.events.pop_front() {
                return Ok(ev);
            }
            if q.closed {
                return Err(RecvTimeoutError::Closed);
            }
            let Some(dl) = deadline else {
                q = self.channel.cv.wait(q).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            let now = Instant::now();
            if now >= dl {
                return Err(RecvTimeoutError::Timeout);
            }
            let wait = dl.saturating_duration_since(now);
            let (next_q, _) = self
                .channel
                .cv
                .wait_timeout(q, wait)
                .unwrap_or_else(|e| e.into_inner());
            q = next_q;
        }
    }

    /// Block up to `timeout` for the next sequenced `(event_seq, MembershipEvent)`.
    ///
    /// Returns [`RecvSequencedError::Lagged`] immediately if ANY event was dropped
    /// before forwarding post-gap events so TCP stream consumers can close and resync.
    pub(crate) fn recv_sequenced_timeout(
        &self,
        timeout: Duration,
    ) -> Result<(u64, MembershipEvent), RecvSequencedError> {
        let deadline = Instant::now().checked_add(timeout);
        let mut q = self.channel.queue.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if q.dropped > 0 {
                return Err(RecvSequencedError::Lagged(q.dropped));
            }
            if let Some(item) = q.events.pop_front() {
                return Ok(item);
            }
            if q.closed {
                return Err(RecvSequencedError::Closed);
            }
            let Some(dl) = deadline else {
                q = self.channel.cv.wait(q).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            let now = Instant::now();
            if now >= dl {
                return Err(RecvSequencedError::Timeout);
            }
            let wait = dl.saturating_duration_since(now);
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
        q.events.pop_front().map(|(_, ev)| ev)
    }

    /// Number of oldest events dropped because this subscriber fell behind its queue bound.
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
    next_seq: u64,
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
                next_seq: 0,
                closed: false,
            }),
        }
    }

    /// Latest monotonic event sequence number published by this hub (`0` before first event).
    pub fn current_seq(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_seq
    }

    /// Register a new live event subscriber with the default queue cap
    /// ([`MAX_SUBSCRIBER_QUEUE_LEN`]).
    pub fn subscribe(&self) -> EventSubscription {
        self.subscribe_with_capacity(MAX_SUBSCRIBER_QUEUE_LEN)
    }

    /// Register a new live event subscriber with an explicit bounded queue capacity.
    pub fn subscribe_with_capacity(&self, capacity: usize) -> EventSubscription {
        let channel = Arc::new(SubChannel::new(capacity));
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

    /// Publish `event` immediately to every active subscriber without blocking,
    /// returning the strictly monotonic event sequence number assigned to it.
    pub fn publish(&self, event: MembershipEvent) -> u64 {
        let (seq, live_subs, hooks) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                return guard.next_seq;
            }
            guard.next_seq = guard.next_seq.saturating_add(1);
            let seq = guard.next_seq;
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
            (seq, live, hooks)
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
            sub.push(seq, event.clone());
        }
        seq
    }

    /// Publish a batch of events atomically per subscriber, acquiring each
    /// subscriber's queue lock once so burst apply waves avoid per-event lock
    /// churn and report queue lag deterministically.
    pub fn publish_batch(&self, events: Vec<MembershipEvent>) -> u64 {
        if events.is_empty() {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            return guard.next_seq;
        }
        let (sequenced, last_seq, live_subs, hooks) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                return guard.next_seq;
            }
            let mut sequenced = Vec::with_capacity(events.len());
            let mut has_departure = false;
            for ev in events {
                if matches!(ev, MembershipEvent::WorkerDeparted { .. }) {
                    has_departure = true;
                }
                guard.next_seq = guard.next_seq.saturating_add(1);
                sequenced.push((guard.next_seq, ev));
            }
            let last_seq = guard.next_seq;
            let mut live = Vec::with_capacity(guard.subscribers.len());
            guard.subscribers.retain(|w| {
                if let Some(arc) = w.upgrade() {
                    live.push(arc);
                    true
                } else {
                    false
                }
            });
            let hooks = if has_departure {
                guard
                    .departure_hooks
                    .iter()
                    .map(|(_, cb)| Arc::clone(cb))
                    .collect()
            } else {
                Vec::new()
            };
            (sequenced, last_seq, live, hooks)
        };

        if !hooks.is_empty() {
            for (_, ev) in &sequenced {
                if let MembershipEvent::WorkerDeparted {
                    worker_id,
                    lease_term,
                    reason,
                } = ev
                {
                    for hook in &hooks {
                        hook(*worker_id, *lease_term, *reason);
                    }
                }
            }
        }

        for sub in live_subs {
            sub.push_batch(&sequenced);
        }
        last_seq
    }

    /// Invoke all registered departure hooks directly (used when `InstallSnapshot`
    /// transitions previously active workers to departed/absent).
    pub fn notify_departure_hooks(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        reason: DepartureReason,
    ) {
        let hooks: Vec<DepartureCallback> = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                return;
            }
            guard
                .departure_hooks
                .iter()
                .map(|(_, cb)| Arc::clone(cb))
                .collect()
        };
        for hook in hooks {
            hook(worker_id, lease_term, reason);
        }
    }

    /// Disconnect all currently attached subscribers without permanently closing
    /// the hub (for example after `InstallSnapshot` replaces state machine history,
    /// forcing subscribers to reconnect and resync cleanly from the new snapshot).
    pub fn disconnect_subscribers(&self) {
        let live_subs = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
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

    /// Number of currently active subscribers.
    pub fn subscriber_count(&self) -> usize {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.subscribers.retain(|w| w.strong_count() > 0);
        guard.subscribers.len()
    }

    /// Permanently close all active subscriptions and prevent future deliveries.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn event_hub_bounded_queue_close_and_departure_hooks() {
        let hub = EventHub::new();
        let sub = hub.subscribe();
        assert_eq!(hub.subscriber_count(), 1);

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&calls);
        let hook_id = hub.register_departure_hook(move |wid, lt, reason| {
            assert_eq!(wid, 7);
            assert_eq!(lt, LeaseTerm(3));
            assert_eq!(reason, DepartureReason::CloudTerminated);
            calls_c.fetch_add(1, Ordering::Relaxed);
        });

        // Overflow subscriber queue by 5 events -> drops oldest, never blocks!
        for i in 0..(MAX_SUBSCRIBER_QUEUE_LEN + 5) {
            hub.publish(MembershipEvent::WorkerDraining {
                worker_id: i as WorkerId,
                lease_term: LeaseTerm(1),
                drain_until_ms: 1000,
            });
        }
        assert_eq!(sub.dropped_count(), 5);
        assert_eq!(
            sub.recv_sequenced_timeout(Duration::from_millis(50)),
            Err(RecvSequencedError::Lagged(5))
        );
        // First surviving event should be worker_id 5.
        assert_eq!(
            sub.try_recv(),
            Some(MembershipEvent::WorkerDraining {
                worker_id: 5,
                lease_term: LeaseTerm(1),
                drain_until_ms: 1000,
            })
        );

        // Departure hook fires on WorkerDeparted and stops after unregister.
        hub.publish(MembershipEvent::WorkerDeparted {
            worker_id: 7,
            lease_term: LeaseTerm(3),
            reason: DepartureReason::CloudTerminated,
        });
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(hub.unregister_departure_hook(hook_id));
        hub.publish(MembershipEvent::WorkerDeparted {
            worker_id: 7,
            lease_term: LeaseTerm(3),
            reason: DepartureReason::CloudTerminated,
        });
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // disconnect_subscribers closes existing sub while allowing new subscribers!
        hub.disconnect_subscribers();
        while sub.try_recv().is_some() {}
        assert_eq!(
            sub.recv_timeout(Duration::from_millis(50)),
            Err(RecvTimeoutError::Closed)
        );
        let sub2 = hub.subscribe();
        assert_eq!(hub.subscriber_count(), 1);
        let seq = hub.publish(MembershipEvent::WorkerDraining {
            worker_id: 99,
            lease_term: LeaseTerm(1),
            drain_until_ms: 500,
        });
        assert_eq!(
            sub2.recv_sequenced_timeout(Duration::from_millis(50)),
            Ok((
                seq,
                MembershipEvent::WorkerDraining {
                    worker_id: 99,
                    lease_term: LeaseTerm(1),
                    drain_until_ms: 500,
                }
            ))
        );

        // Permanent close_all prevents future subscriptions from staying open.
        hub.close_all();
        assert_eq!(
            sub2.recv_timeout(Duration::from_millis(50)),
            Err(RecvTimeoutError::Closed)
        );
    }

    #[test]
    fn recv_timeout_handles_duration_max_without_overflow_panic() {
        let hub = EventHub::new();
        let sub = hub.subscribe();
        hub.publish(MembershipEvent::WorkerDraining {
            worker_id: 1,
            lease_term: LeaseTerm(1),
            drain_until_ms: 10,
        });
        let ev = sub.recv_timeout(Duration::MAX).expect("no overflow panic");
        assert!(matches!(ev, MembershipEvent::WorkerDraining { .. }));
    }
}
