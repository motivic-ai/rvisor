//! Injectable wall-clock abstraction for deterministic time-travel GC testing.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Wall-clock source returning milliseconds since the Unix epoch.
pub trait Clock: Send + Sync {
    /// Return the current time in milliseconds since `UNIX_EPOCH`.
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

/// Default wall clock backed by [`SystemTime::now`].
#[derive(Copy, Clone, Debug, Default)]
pub struct SystemClock;

impl SystemClock {
    /// Return the current system wall-clock timestamp in milliseconds since `UNIX_EPOCH`.
    pub fn current_unix_ms() -> u64 {
        let dur = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)
    }
}

impl Clock for SystemClock {
    fn now_unix_ms(&self) -> u64 {
        Self::current_unix_ms()
    }
}

/// Deterministic, thread-safe manually controlled clock for tests.
#[derive(Debug)]
pub struct ManualClock {
    now_ms: AtomicU64,
}

impl ManualClock {
    /// Construct a manual clock initialized to `initial_unix_ms`.
    pub fn new(initial_unix_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(initial_unix_ms),
        }
    }

    /// Set the current timestamp to `unix_ms`.
    pub fn set(&self, unix_ms: u64) {
        self.now_ms.store(unix_ms, Ordering::Release);
    }

    /// Advance the clock by `delta_ms` (saturating at `u64::MAX`) and return the new time.
    pub fn advance(&self, delta_ms: u64) -> u64 {
        let mut cur = self.now_ms.load(Ordering::Acquire);
        loop {
            let next = cur.saturating_add(delta_ms);
            match self
                .now_ms
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return next,
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Clock for ManualClock {
    fn now_unix_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Acquire)
    }
}
