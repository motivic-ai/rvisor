use std::collections::VecDeque;

use rvisor_protocol::{JobId, JobTier};

use super::constraints::{BPS_SCALE, DEFAULT_MAX_OBSERVATIONS, JobPlacementConstraints};

/// Fixed-capacity ring buffer owned by the scheduler core (never inside a hook)
/// so swapping or deleting a [`UsageEstimator`] hook warm-starts immediately
/// from raw heartbeat observations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObservationRing<T, const N: usize> {
    buf: VecDeque<T>,
}

impl<T, const N: usize> Default for ObservationRing<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const N: usize> ObservationRing<T, N> {
    /// Creates an empty ring buffer with fixed upper bound `N`.
    pub fn new() -> Self {
        Self {
            buf: VecDeque::with_capacity(N),
        }
    }

    /// Maximum number of entries retained before oldest entries are evicted.
    #[inline]
    pub const fn capacity(&self) -> usize {
        N
    }

    /// Number of entries currently stored.
    #[inline]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Returns `true` when no observations have been recorded yet.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Pushes a new observation, evicting the oldest entry if full.
    pub fn push(&mut self, item: T) {
        if N == 0 {
            return;
        }
        if self.buf.len() == N {
            self.buf.pop_front();
        }
        self.buf.push_back(item);
    }

    /// Returns the most recently pushed observation, if any.
    #[inline]
    pub fn latest(&self) -> Option<&T> {
        self.buf.back()
    }

    /// Iterates observations from oldest to newest.
    #[inline]
    pub fn iter(&self) -> std::collections::vec_deque::Iter<'_, T> {
        self.buf.iter()
    }

    /// Removes all stored observations.
    pub fn clear(&mut self) {
        self.buf.clear();
    }
}

/// Raw per-job usage observation ingested from batched worker heartbeats,
/// including two-level nested cgroup memory accounting (`warden` + `guest`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct UsageObservation {
    pub timestamp_unix_ms: u64,
    /// Interval peak RSS reported by the parent job cgroup (`memory.peak` reset per interval).
    pub cgroup_interval_peak_rss_mib: u64,
    /// Live CPU consumption over the heartbeat interval in milli-vCPUs.
    pub cpu_usage_millis: u32,
    /// Memory PSI `some avg10` in basis points (`0..=10_000`).
    pub psi_mem_some_avg10_bps: u16,
    /// CPU PSI `some avg10` in basis points (`0..=10_000`).
    pub psi_cpu_some_avg10_bps: u16,
    /// Nested cgroup RSS attributed to the `warden` process itself (MiB).
    pub warden_rss_mib: u64,
    /// Nested cgroup RSS attributed to the sandboxed `guest` workload (MiB).
    pub guest_rss_mib: u64,
}

impl UsageObservation {
    /// Total nested cgroup memory (`warden_rss_mib + guest_rss_mib`).
    #[inline]
    pub const fn nested_cgroup_rss_mib(&self) -> u64 {
        self.warden_rss_mib.saturating_add(self.guest_rss_mib)
    }

    /// Conservative peak RSS accounting for both interval peak and nested cgroup sum.
    #[inline]
    pub const fn effective_peak_rss_mib(&self) -> u64 {
        let nested = self.nested_cgroup_rss_mib();
        if self.cgroup_interval_peak_rss_mib > nested {
            self.cgroup_interval_peak_rss_mib
        } else {
            nested
        }
    }
}

/// Estimated live resource footprint for a single placed job.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct UsageEstimate {
    pub cpu_millis: u32,
    pub ram_mib: u64,
    pub warden_rss_mib: u64,
    pub guest_rss_mib: u64,
}

/// Core-owned per-job state pairing immutable placement constraints with a
/// bounded raw observation ring buffer.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackedJobUsage {
    pub job_id: JobId,
    pub placed_at_unix_ms: u64,
    pub constraints: JobPlacementConstraints,
    pub observations: ObservationRing<UsageObservation, DEFAULT_MAX_OBSERVATIONS>,
}

impl TrackedJobUsage {
    /// Creates a newly placed job record with an empty raw observation ring.
    pub fn new(
        job_id: JobId,
        placed_at_unix_ms: u64,
        constraints: JobPlacementConstraints,
    ) -> Self {
        Self {
            job_id,
            placed_at_unix_ms,
            constraints,
            observations: ObservationRing::new(),
        }
    }

    /// Appends a raw heartbeat observation into the core-owned ring buffer.
    pub fn record_observation(&mut self, obs: UsageObservation) {
        self.observations.push(obs);
    }
}

/// Pluggable estimator that computes live effective CPU/RAM charges from the
/// core-owned [`TrackedJobUsage`] observation ring.
pub trait UsageEstimator: Send + Sync {
    /// Stable name for observability and chain hashing.
    fn name(&self) -> &'static str;

    /// Initial effective resource charge applied to a newly placed job before
    /// its first worker heartbeat observation arrives.
    fn initial_effective_charge(&self, constraints: &JobPlacementConstraints) -> UsageEstimate;

    /// Computes live effective resource usage from the core-owned observation ring.
    fn estimate(&self, job: &TrackedJobUsage, now_unix_ms: u64) -> UsageEstimate;
}

/// Default built-in exponentially-decaying peak-hold estimator ("EQ Peak-Hold"):
///
/// `peak(t) = max(obs, prev_peak * 2^(-dt / half_life_ms))`
///
/// Clamped to `[floor, limit]`, with configurable `startup_reservation_weight_bps`
/// for newly placed `Spot` / `Batch` jobs before their first heartbeat arrives.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct EqPeakHoldEstimator {
    /// Exponential decay half-life for RAM peak-hold (ms).
    pub ram_half_life_ms: u64,
    /// Exponential decay half-life for CPU peak-hold (ms).
    pub cpu_half_life_ms: u64,
    /// Minimum RAM floor in MiB (clamped against job `ram_limit_mib`).
    pub ram_floor_mib: u64,
    /// Minimum CPU floor in milli-vCPUs (clamped against job `vcpus_limit_millis`).
    pub cpu_floor_millis: u32,
    /// Initial effective reservation weight in basis points (`0..=10_000`) for
    /// newly placed `Spot` and `Batch` jobs before their first heartbeat arrives.
    pub startup_reservation_weight_bps: u16,
}

impl Default for EqPeakHoldEstimator {
    fn default() -> Self {
        Self {
            ram_half_life_ms: 60_000,
            cpu_half_life_ms: 30_000,
            ram_floor_mib: 64,
            cpu_floor_millis: 25,
            startup_reservation_weight_bps: 5_000,
        }
    }
}

impl EqPeakHoldEstimator {
    /// Computes `prev * 2^(-dt_ms / half_life_ms)` safely without NaN/Inf.
    #[inline]
    fn decay(prev: f64, dt_ms: u64, half_life_ms: u64) -> f64 {
        if dt_ms == 0 || prev <= 0.0 {
            return prev;
        }
        if half_life_ms == 0 {
            return 0.0;
        }
        let exponent = -((dt_ms as f64) / (half_life_ms as f64));
        prev * exponent.exp2()
    }

    #[inline]
    fn scale_bps_u64(value: u64, bps: u16) -> u64 {
        let clamped = u64::from(bps.min(BPS_SCALE as u16));
        (value.saturating_mul(clamped)).div_ceil(BPS_SCALE)
    }

    #[inline]
    fn scale_bps_u32(value: u32, bps: u16) -> u32 {
        let clamped = u64::from(bps.min(BPS_SCALE as u16));
        let scaled = (u64::from(value).saturating_mul(clamped)).div_ceil(BPS_SCALE);
        scaled.min(u64::from(u32::MAX)) as u32
    }
}

impl UsageEstimator for EqPeakHoldEstimator {
    fn name(&self) -> &'static str {
        "eq_peak_hold"
    }

    fn initial_effective_charge(&self, constraints: &JobPlacementConstraints) -> UsageEstimate {
        let (raw_cpu, raw_ram) = match constraints.tier {
            JobTier::OnDemand => (
                constraints.vcpus_requested_millis,
                constraints.ram_requested_mib,
            ),
            JobTier::Spot | JobTier::Batch => (
                Self::scale_bps_u32(
                    constraints.vcpus_requested_millis,
                    self.startup_reservation_weight_bps,
                ),
                Self::scale_bps_u64(
                    constraints.ram_requested_mib,
                    self.startup_reservation_weight_bps,
                ),
            ),
        };
        let cpu_floor = self.cpu_floor_millis.min(constraints.vcpus_limit_millis);
        let ram_floor = self.ram_floor_mib.min(constraints.ram_limit_mib);
        let ram_mib = raw_ram.clamp(ram_floor, constraints.ram_limit_mib);
        let cpu_millis = raw_cpu.clamp(cpu_floor, constraints.vcpus_limit_millis);
        UsageEstimate {
            cpu_millis,
            ram_mib,
            warden_rss_mib: 0,
            guest_rss_mib: ram_mib,
        }
    }

    fn estimate(&self, job: &TrackedJobUsage, now_unix_ms: u64) -> UsageEstimate {
        let mut iter = job.observations.iter();
        let Some(first) = iter.next() else {
            return self.initial_effective_charge(&job.constraints);
        };

        let mut peak_ram = first.effective_peak_rss_mib() as f64;
        let mut peak_cpu = f64::from(first.cpu_usage_millis);
        let mut prev_ts = first.timestamp_unix_ms;
        let mut latest_warden = first.warden_rss_mib;
        let mut latest_guest = first.guest_rss_mib;

        for obs in iter {
            let dt = obs.timestamp_unix_ms.saturating_sub(prev_ts);
            let decayed_ram = Self::decay(peak_ram, dt, self.ram_half_life_ms);
            let decayed_cpu = Self::decay(peak_cpu, dt, self.cpu_half_life_ms);
            peak_ram = decayed_ram.max(obs.effective_peak_rss_mib() as f64);
            peak_cpu = decayed_cpu.max(f64::from(obs.cpu_usage_millis));
            if obs.timestamp_unix_ms >= prev_ts {
                prev_ts = obs.timestamp_unix_ms;
            }
            latest_warden = obs.warden_rss_mib;
            latest_guest = obs.guest_rss_mib;
        }

        if now_unix_ms > prev_ts {
            let dt_now = now_unix_ms - prev_ts;
            peak_ram = Self::decay(peak_ram, dt_now, self.ram_half_life_ms);
            peak_cpu = Self::decay(peak_cpu, dt_now, self.cpu_half_life_ms);
        }

        let ram_floor = self.ram_floor_mib.min(job.constraints.ram_limit_mib);
        let cpu_floor = self
            .cpu_floor_millis
            .min(job.constraints.vcpus_limit_millis);

        let ram_mib = (peak_ram.ceil() as u64).clamp(ram_floor, job.constraints.ram_limit_mib);
        let cpu_millis =
            (peak_cpu.ceil() as u32).clamp(cpu_floor, job.constraints.vcpus_limit_millis);

        UsageEstimate {
            cpu_millis,
            ram_mib,
            warden_rss_mib: latest_warden,
            guest_rss_mib: latest_guest,
        }
    }
}
