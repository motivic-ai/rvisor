//! Monotonic lease fence calculation from [`RuntimeStartColdBoot::lease_deadline_ms`].
//!
//! Leases are strictly monotonic durations relative to receipt (never wall-clock
//! timestamps) so clock adjustments cannot extend or prematurely trip a warden's fence.

use std::time::{Duration, Instant};

use rvisor_protocol::RuntimeStartColdBoot;

/// Monotonic deadline tracking when a warden must fence itself if its lease is not renewed.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LeaseFence {
    started_at: Instant,
    duration: Duration,
    deadline: Option<Instant>,
}

impl LeaseFence {
    /// Compute a monotonic lease fence anchored at `Instant::now()` from a
    /// [`RuntimeStartColdBoot`] instruction.
    pub fn from_start(start: &RuntimeStartColdBoot) -> Self {
        Self::from_start_at(start, Instant::now())
    }

    /// Compute a monotonic lease fence anchored at `received_at` from a
    /// [`RuntimeStartColdBoot`] instruction.
    pub fn from_start_at(start: &RuntimeStartColdBoot, received_at: Instant) -> Self {
        Self::from_instant_and_ms(received_at, start.lease_deadline_ms)
    }

    /// Compute a monotonic lease fence anchored at `Instant::now()` from a
    /// duration in milliseconds.
    pub fn from_duration_ms(lease_deadline_ms: u64) -> Self {
        Self::from_instant_and_ms(Instant::now(), lease_deadline_ms)
    }

    /// Compute a monotonic lease fence anchored at `received_at` from a
    /// duration in milliseconds.
    ///
    /// Uses checked monotonic addition so absurdly large millisecond values (e.g.
    /// `u64::MAX`) never panic on overflow.
    pub fn from_instant_and_ms(received_at: Instant, lease_deadline_ms: u64) -> Self {
        let duration = Duration::from_millis(lease_deadline_ms);
        let deadline = received_at.checked_add(duration);
        Self {
            started_at: received_at,
            duration,
            deadline,
        }
    }

    /// Monotonic instant when this lease fence was anchored.
    pub const fn started_at(&self) -> Instant {
        self.started_at
    }

    /// Requested lease duration.
    pub const fn duration(&self) -> Duration {
        self.duration
    }

    /// Monotonic deadline instant, or `None` if `started_at + duration` overflowed [`Instant`].
    pub const fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Returns `true` if the lease fence has expired as of `Instant::now()`.
    pub fn is_expired(&self) -> bool {
        self.is_expired_at(Instant::now())
    }

    /// Returns `true` if the lease fence has expired as of `now`.
    pub fn is_expired_at(&self, now: Instant) -> bool {
        match self.deadline {
            Some(deadline) => now >= deadline,
            None => now.saturating_duration_since(self.started_at) >= self.duration,
        }
    }

    /// Time remaining until the fence expires as of `Instant::now()` (`Duration::ZERO` if expired).
    pub fn remaining(&self) -> Duration {
        self.remaining_at(Instant::now())
    }

    /// Monotonically extend this fence to at least `received_at + lease_deadline_ms`.
    ///
    /// Never shortens an already longer deadline (protects against delayed renewals).
    pub fn extend_monotonic_at(&self, received_at: Instant, lease_deadline_ms: u64) -> Self {
        let candidate = Self::from_instant_and_ms(received_at, lease_deadline_ms);
        match (self.deadline, candidate.deadline) {
            (None, _) => *self,
            (Some(_), None) => candidate,
            (Some(cur), Some(new)) if new > cur => candidate,
            (Some(_), Some(_)) => *self,
        }
    }

    /// Time remaining until the fence expires as of `now` (`Duration::ZERO` if expired).
    pub fn remaining_at(&self, now: Instant) -> Duration {
        match self.deadline {
            Some(deadline) => deadline.saturating_duration_since(now),
            None => self
                .duration
                .saturating_sub(now.saturating_duration_since(self.started_at)),
        }
    }
}

#[cfg(test)]
mod tests {
    use rvisor_protocol::{Attempt, BlobId, JobId, PlacementEpoch};

    use super::*;

    fn sample_start(lease_deadline_ms: u64) -> RuntimeStartColdBoot {
        RuntimeStartColdBoot {
            job_id: JobId::new(1, 1),
            worker_id: 7,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob: BlobId::ZERO,
            lease_deadline_ms,
        }
    }

    #[test]
    fn monotonic_deadline_and_remaining() {
        let t0 = Instant::now();
        let fence = LeaseFence::from_start_at(&sample_start(15_000), t0);

        assert_eq!(fence.started_at(), t0);
        assert_eq!(fence.duration(), Duration::from_secs(15));
        assert_eq!(fence.deadline(), Some(t0 + Duration::from_secs(15)));

        assert!(!fence.is_expired_at(t0));
        assert_eq!(fence.remaining_at(t0), Duration::from_secs(15));

        let t_mid = t0 + Duration::from_secs(6);
        assert!(!fence.is_expired_at(t_mid));
        assert_eq!(fence.remaining_at(t_mid), Duration::from_secs(9));

        let t_end = t0 + Duration::from_secs(15);
        assert!(fence.is_expired_at(t_end));
        assert_eq!(fence.remaining_at(t_end), Duration::ZERO);

        let t_past = t0 + Duration::from_secs(20);
        assert!(fence.is_expired_at(t_past));
        assert_eq!(fence.remaining_at(t_past), Duration::ZERO);
    }

    #[test]
    fn zero_lease_is_immediately_expired() {
        let t0 = Instant::now();
        let fence = LeaseFence::from_instant_and_ms(t0, 0);
        assert!(fence.is_expired_at(t0));
        assert_eq!(fence.remaining_at(t0), Duration::ZERO);
        assert!(fence.is_expired());
    }

    #[test]
    fn huge_lease_never_panics_on_overflow() {
        let t0 = Instant::now();
        let fence = LeaseFence::from_instant_and_ms(t0, u64::MAX);
        assert!(!fence.is_expired_at(t0));
        assert_eq!(fence.remaining_at(t0), Duration::from_millis(u64::MAX));
    }
}
