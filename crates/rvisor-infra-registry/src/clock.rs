//! Injectable wall-clock abstraction backed by [`rvisor_common::clock`].

pub use rvisor_common::clock::{Clock, SystemClock};

/// Deterministic, thread-safe manually controlled clock for tests.
///
/// Wraps [`rvisor_common::clock::ManualClock`] while preserving the millisecond
/// `set(u64)` and `advance(u64)` methods used by registry and cross-crate tests.
#[derive(Debug, Default)]
pub struct ManualClock(rvisor_common::clock::ManualClock);

impl ManualClock {
    /// Construct a manual clock initialized to `initial_unix_ms`.
    pub const fn new(initial_unix_ms: u64) -> Self {
        Self(rvisor_common::clock::ManualClock::new(initial_unix_ms))
    }

    /// Read the current timestamp in milliseconds.
    pub fn now_ms(&self) -> u64 {
        self.0.now_ms()
    }

    /// Set the current timestamp to `unix_ms`.
    pub fn set(&self, unix_ms: u64) {
        self.0.set_ms(unix_ms);
    }

    /// Set the current timestamp to `unix_ms` (alias for [`Self::set`]).
    pub fn set_ms(&self, unix_ms: u64) {
        self.0.set_ms(unix_ms);
    }

    /// Advance the clock by `delta_ms` (saturating at `u64::MAX`) and return the new time.
    pub fn advance(&self, delta_ms: u64) -> u64 {
        self.0.advance_ms(delta_ms)
    }

    /// Advance the clock by `delta_ms` (alias for [`Self::advance`]).
    pub fn advance_ms(&self, delta_ms: u64) -> u64 {
        self.0.advance_ms(delta_ms)
    }
}

impl Clock for ManualClock {
    fn now_unix_ms(&self) -> u64 {
        self.0.now_unix_ms()
    }
}
