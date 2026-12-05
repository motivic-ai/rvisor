//! Deterministic per-node clock skew hook implementing [`crate::util::Clock`].

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use crate::util::Clock;

use super::rng::ChaosRng;

/// Decorator around any [`Clock`] applying a mutable signed millisecond skew offset.
///
/// Negative skew saturates safely at `0` so timestamps never underflow `u64`.
pub struct SkewedClock {
    base: Arc<dyn Clock>,
    skew_ms: AtomicI64,
}

impl fmt::Debug for SkewedClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SkewedClock")
            .field("skew_ms", &self.skew_ms())
            .field("now_unix_ms", &self.now_unix_ms())
            .finish()
    }
}

impl SkewedClock {
    /// Wrap `base` with an initial signed millisecond skew offset.
    pub fn new(base: Arc<dyn Clock>, initial_skew_ms: i64) -> Self {
        Self {
            base,
            skew_ms: AtomicI64::new(initial_skew_ms),
        }
    }

    /// Set the signed skew offset in milliseconds.
    pub fn set_skew_ms(&self, skew_ms: i64) {
        self.skew_ms.store(skew_ms, Ordering::Release);
    }

    /// Return the current signed skew offset in milliseconds.
    pub fn skew_ms(&self) -> i64 {
        self.skew_ms.load(Ordering::Acquire)
    }

    /// Sample a deterministic skew in `-max_abs_ms..=max_abs_ms`, apply it, and return the
    /// applied offset in milliseconds.
    pub fn apply_random_skew(&self, rng: &mut ChaosRng, max_abs_ms: i64) -> i64 {
        let bound = max_abs_ms.saturating_abs();
        let next = if bound == 0 {
            0
        } else {
            rng.gen_i64_range(-bound, bound)
        };
        self.set_skew_ms(next);
        next
    }
}

impl Clock for SkewedClock {
    fn now_unix_ms(&self) -> u64 {
        let base = self.base.now_unix_ms();
        let offset = i128::from(self.skew_ms.load(Ordering::Acquire));
        let adjusted = i128::from(base).saturating_add(offset);
        if adjusted <= 0 {
            0
        } else {
            u64::try_from(adjusted).unwrap_or(u64::MAX)
        }
    }
}
