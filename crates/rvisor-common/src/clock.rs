//! Injectable wall-clock abstraction for deterministic testing and production services.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Wall-clock source returning milliseconds since the Unix epoch.
pub trait Clock: Send + Sync {
    /// Current Unix timestamp in milliseconds.
    fn now_unix_ms(&self) -> u64;

    /// Current Unix timestamp in whole seconds.
    fn now_unix_secs(&self) -> u64 {
        self.now_unix_ms() / 1_000
    }
}

/// Production clock backed by [`SystemTime::now`].
#[derive(Copy, Clone, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }
}

/// Thread-safe manually controlled clock for deterministic tests.
#[derive(Debug, Default)]
pub struct ManualClock {
    now_ms: AtomicU64,
}

impl ManualClock {
    /// Construct a new manual clock initialized to `initial_ms` since the Unix epoch.
    pub const fn new(initial_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(initial_ms),
        }
    }

    /// Read the current timestamp in milliseconds.
    pub fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Acquire)
    }

    /// Set the clock to `ms` milliseconds since the Unix epoch.
    pub fn set_ms(&self, ms: u64) {
        self.now_ms.store(ms, Ordering::Release);
    }

    /// Advance the clock by `delta_ms` milliseconds (saturating at `u64::MAX`), returning the new time.
    pub fn advance_ms(&self, delta_ms: u64) -> u64 {
        let mut prev = self.now_ms.load(Ordering::Acquire);
        loop {
            let next = prev.saturating_add(delta_ms);
            match self
                .now_ms
                .compare_exchange_weak(prev, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return next,
                Err(actual) => prev = actual,
            }
        }
    }

    /// Advance the clock by `delta` (truncating sub-millisecond remainder, saturating at `u64::MAX`).
    pub fn advance(&self, delta: Duration) -> u64 {
        let delta_ms = u64::try_from(delta.as_millis()).unwrap_or(u64::MAX);
        self.advance_ms(delta_ms)
    }
}

impl Clock for ManualClock {
    fn now_unix_ms(&self) -> u64 {
        self.now_ms()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_clock_operations() {
        let clock = ManualClock::new(1_700_000_000_500);
        assert_eq!(clock.now_unix_ms(), 1_700_000_000_500);
        assert_eq!(clock.now_unix_secs(), 1_700_000_000);
        assert_eq!(clock.advance_ms(500), 1_700_000_001_000);
        assert_eq!(clock.advance(Duration::from_secs(2)), 1_700_000_003_000);
        clock.set_ms(42);
        assert_eq!(clock.now_ms(), 42);
        assert_eq!(clock.advance_ms(u64::MAX), u64::MAX);
    }

    #[test]
    fn system_clock_returns_nonzero_epoch() {
        let clock = SystemClock;
        assert!(clock.now_unix_ms() > 1_000_000_000_000);
        assert_eq!(clock.now_unix_secs(), clock.now_unix_ms() / 1_000);
    }
}
