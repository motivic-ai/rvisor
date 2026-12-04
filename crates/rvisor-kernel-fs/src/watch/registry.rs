//! Bounded, lock-light per-VFS mutation watch registry and subscriber streams.

use super::event::{FsWatchEvent, FsWatchEventKind, normalize_watch_path, path_matches_watch};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

/// Default per-subscriber event queue capacity.
pub const DEFAULT_WATCH_CAPACITY: usize = 256;
/// Minimum clamped per-subscriber event queue capacity.
pub const MIN_WATCH_CAPACITY: usize = 16;
/// Maximum clamped per-subscriber event queue capacity.
pub const MAX_WATCH_CAPACITY: usize = 4096;

/// Error returned by [`FsWatchSubscription::recv_timeout`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum WatchRecvError {
    /// No event arrived before the requested timeout elapsed.
    Timeout,
    /// The subscription or registry was closed and no buffered events remain.
    Disconnected,
}

struct QueueState {
    events: VecDeque<FsWatchEvent>,
    overflow_seq: Option<u64>,
    closed: bool,
}

struct SubscriberInner {
    id: u64,
    watch_path: String,
    recursive: bool,
    capacity: usize,
    state: Mutex<QueueState>,
    ready: Condvar,
}

impl SubscriberInner {
    fn matches(&self, path: &str, old_path: Option<&str>) -> bool {
        if path_matches_watch(&self.watch_path, path, self.recursive) {
            return true;
        }
        if let Some(old) = old_path {
            return path_matches_watch(&self.watch_path, old, self.recursive);
        }
        false
    }

    fn push(&self, event: FsWatchEvent) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return;
        }
        if let Some(ov_seq) = state.overflow_seq
            && state.events.len() < self.capacity
        {
            state.overflow_seq = None;
            state.events.push_back(FsWatchEvent {
                seq: ov_seq,
                kind: FsWatchEventKind::Overflow,
                path: self.watch_path.clone(),
                old_path: None,
                is_dir: false,
            });
        }
        if state.events.len() >= self.capacity {
            state.overflow_seq = Some(event.seq);
        } else {
            state.events.push_back(event);
        }
        self.ready.notify_one();
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.closed {
            state.closed = true;
            self.ready.notify_all();
        }
    }

    fn pop_locked(&self, state: &mut QueueState) -> Option<FsWatchEvent> {
        if let Some(ev) = state.events.pop_front() {
            return Some(ev);
        }
        if let Some(ov_seq) = state.overflow_seq.take() {
            return Some(FsWatchEvent {
                seq: ov_seq,
                kind: FsWatchEventKind::Overflow,
                path: self.watch_path.clone(),
                old_path: None,
                is_dir: false,
            });
        }
        None
    }
}

/// Per-VFS mutation watch registry.
///
/// When no subscriptions are active (`has_watchers() == false`), VFS mutation
/// hooks perform only a single relaxed atomic load — zero allocations, zero
/// path resolutions, and zero lock acquisitions.
pub struct FsWatchRegistry {
    active_count: AtomicUsize,
    next_seq: AtomicU64,
    next_sub_id: AtomicU64,
    subscribers: RwLock<Vec<Arc<SubscriberInner>>>,
}

impl Default for FsWatchRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl FsWatchRegistry {
    /// Construct an empty watch registry.
    pub fn new() -> Self {
        Self {
            active_count: AtomicUsize::new(0),
            next_seq: AtomicU64::new(1),
            next_sub_id: AtomicU64::new(1),
            subscribers: RwLock::new(Vec::new()),
        }
    }

    /// Fast-path check for VFS mutation hooks.
    #[inline]
    pub fn has_watchers(&self) -> bool {
        self.active_count.load(Ordering::Relaxed) > 0
    }

    /// Number of currently active watch subscriptions.
    #[inline]
    pub fn active_count(&self) -> usize {
        self.active_count.load(Ordering::Acquire)
    }

    /// Subscribe to mutation events under `path`.
    ///
    /// `capacity` is clamped to `[MIN_WATCH_CAPACITY, MAX_WATCH_CAPACITY]`.
    pub fn subscribe(
        self: &Arc<Self>,
        path: &str,
        recursive: bool,
        capacity: usize,
    ) -> FsWatchSubscription {
        let cap = capacity.clamp(MIN_WATCH_CAPACITY, MAX_WATCH_CAPACITY);
        let watch_path = normalize_watch_path(path);
        let id = self.next_sub_id.fetch_add(1, Ordering::Relaxed);
        let inner = Arc::new(SubscriberInner {
            id,
            watch_path,
            recursive,
            capacity: cap,
            state: Mutex::new(QueueState {
                events: VecDeque::with_capacity(cap.min(64)),
                overflow_seq: None,
                closed: false,
            }),
            ready: Condvar::new(),
        });
        {
            let mut subs = self.subscribers.write().unwrap_or_else(|e| e.into_inner());
            subs.push(Arc::clone(&inner));
            self.active_count.fetch_add(1, Ordering::Release);
        }
        FsWatchSubscription {
            registry: Arc::clone(self),
            inner,
        }
    }

    /// Emit a VFS mutation event to all matching subscribers.
    ///
    /// Callers on VFS hot paths should guard path construction with
    /// [`Self::has_watchers`] before calling this method.
    pub fn emit(
        &self,
        kind: FsWatchEventKind,
        path: String,
        old_path: Option<String>,
        is_dir: bool,
    ) {
        if !self.has_watchers() {
            return;
        }
        let path = normalize_watch_path(&path);
        let old_path = old_path.map(|p| normalize_watch_path(&p));
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let event = FsWatchEvent {
            seq,
            kind,
            path,
            old_path,
            is_dir,
        };
        let subs = self.subscribers.read().unwrap_or_else(|e| e.into_inner());
        for sub in subs.iter() {
            if sub.matches(&event.path, event.old_path.as_deref()) {
                sub.push(event.clone());
            }
        }
    }

    /// Close all active subscriptions and wake any blocked readers (used on sandbox teardown).
    pub fn close_all(&self) {
        let removed = {
            let mut subs = self.subscribers.write().unwrap_or_else(|e| e.into_inner());
            let count = subs.len();
            if count > 0 {
                self.active_count.fetch_sub(count, Ordering::Release);
            }
            core::mem::take(&mut *subs)
        };
        for sub in removed {
            sub.close();
        }
    }

    fn unsubscribe(&self, id: u64) {
        let mut subs = self.subscribers.write().unwrap_or_else(|e| e.into_inner());
        let before = subs.len();
        subs.retain(|s| s.id != id);
        let removed = before - subs.len();
        if removed > 0 {
            self.active_count.fetch_sub(removed, Ordering::Release);
        }
    }
}

/// Active subscription handle to a [`FsWatchRegistry`].
///
/// Automatically unregisters itself and wakes any blocked readers on [`Drop`].
pub struct FsWatchSubscription {
    registry: Arc<FsWatchRegistry>,
    inner: Arc<SubscriberInner>,
}

impl FsWatchSubscription {
    /// Canonical watch root path for this subscription.
    pub fn path(&self) -> &str {
        &self.inner.watch_path
    }

    /// Whether this subscription watches descendants recursively.
    pub fn is_recursive(&self) -> bool {
        self.inner.recursive
    }

    /// Bounded queue capacity of this subscription.
    pub fn capacity(&self) -> usize {
        self.inner.capacity
    }

    /// Close this subscription, unregister it from the registry, and wake blocked readers.
    pub fn close(&self) {
        self.registry.unsubscribe(self.inner.id);
        self.inner.close();
    }

    /// Non-blocking receive of the next queued event.
    pub fn try_recv(&self) -> Option<FsWatchEvent> {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        self.inner.pop_locked(&mut state)
    }

    /// Block until an event arrives or the subscription is closed and drained.
    pub fn recv(&self) -> Option<FsWatchEvent> {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(ev) = self.inner.pop_locked(&mut state) {
                return Some(ev);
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

    /// Block until an event arrives, `timeout` elapses, or the subscription closes.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<FsWatchEvent, WatchRecvError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(ev) = self.inner.pop_locked(&mut state) {
                return Ok(ev);
            }
            if state.closed {
                return Err(WatchRecvError::Disconnected);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(WatchRecvError::Timeout);
            }
            let remaining = deadline.saturating_duration_since(now);
            let (guard, wait_res) = self
                .inner
                .ready
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            if wait_res.timed_out() {
                if let Some(ev) = self.inner.pop_locked(&mut state) {
                    return Ok(ev);
                }
                if state.closed {
                    return Err(WatchRecvError::Disconnected);
                }
                return Err(WatchRecvError::Timeout);
            }
        }
    }
}

impl Drop for FsWatchSubscription {
    fn drop(&mut self) {
        self.close();
    }
}
