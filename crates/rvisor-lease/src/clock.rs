//! Injectable clock abstraction for deterministic lease, recall, pause, and leader-grace timing.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Millisecond time source injected into lease services and adapters.
pub trait Clock: Send + Sync {
    /// Current time in milliseconds since Unix epoch.
    fn now_unix_ms(&self) -> u64;
}

impl<C: Clock + ?Sized> Clock for &C {
    fn now_unix_ms(&self) -> u64 {
        (**self).now_unix_ms()
    }
}

impl<C: Clock + ?Sized> Clock for Arc<C> {
    fn now_unix_ms(&self) -> u64 {
        (**self).now_unix_ms()
    }
}

/// Real system clock backed by [`SystemTime::now`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix_ms(&self) -> u64 {
        let dur = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)
    }
}

/// Deterministic manual clock for testing TTL expiry, recall silence, progress, pause, and
/// leader-grace timers without sleeping.
#[derive(Debug, Default)]
pub struct ManualClock {
    now_ms: AtomicU64,
}

impl ManualClock {
    /// Create a [`ManualClock`] initialized to `initial_unix_ms`.
    pub fn new(initial_unix_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(initial_unix_ms),
        }
    }

    /// Return the current timestamp in milliseconds.
    pub fn now(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }

    /// Advance the clock forward by `delta_ms` milliseconds (saturating at `u64::MAX`),
    /// returning the new timestamp.
    pub fn advance_ms(&self, delta_ms: u64) -> u64 {
        let mut next = 0;
        let _ = self
            .now_ms
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                next = cur.saturating_add(delta_ms);
                Some(next)
            });
        next
    }

    /// Set the clock explicitly to `unix_ms`.
    pub fn set(&self, unix_ms: u64) {
        self.now_ms.store(unix_ms, Ordering::SeqCst);
    }

    /// Alias for [`ManualClock::set`] matching `rvisor-infra-volume`.
    pub fn set_ms(&self, unix_ms: u64) {
        self.set(unix_ms);
    }
}

impl Clock for ManualClock {
    fn now_unix_ms(&self) -> u64 {
        self.now()
    }
}
