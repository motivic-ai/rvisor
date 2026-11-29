//! Injectable clock abstraction for deterministic lease, recall, and pause timing.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Monotonic / wall-clock millisecond time source injected into the volume service.
pub trait Clock: Send + Sync {
    /// Current time in milliseconds since Unix epoch.
    fn now_unix_ms(&self) -> u64;
}

/// Real system clock backed by [`SystemTime::now`].
#[derive(Copy, Clone, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix_ms(&self) -> u64 {
        let dur = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)
    }
}

/// Deterministic manual clock for testing recall silence, progress, pause, and leader-grace timers.
#[derive(Debug)]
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

    /// Advance the clock forward by `delta_ms` milliseconds, returning the new timestamp.
    pub fn advance_ms(&self, delta_ms: u64) -> u64 {
        let prev = self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
        prev.saturating_add(delta_ms)
    }

    /// Set the clock explicitly to `unix_ms`.
    pub fn set_ms(&self, unix_ms: u64) {
        self.now_ms.store(unix_ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_unix_ms(&self) -> u64 {
        self.now()
    }
}
