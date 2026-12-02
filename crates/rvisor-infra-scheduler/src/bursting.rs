//! Sans-I/O two-ledger bursting scheduler core, rich job placement constraints,
//! NUMA-isolated `sensitive` worker pool enforcement, core-owned raw observation
//! ring buffer with exponentially-decaying peak-hold [`UsageEstimator`], and
//! tier-weighted [`WorkerOomCore`] (`#687` Sections 4 & 5).
//!
//! All state transitions and decisions are pure, deterministic, and free of I/O
//! or `unsafe` code so discrete-event simulation (DES) replay is bit-identical.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;

use rvisor_protocol::{GpuClass, HostArch, JobId, JobRuntime, JobTier, WorkerId};

/// Minimum and default requested/limit vCPU in milli-vCPUs (`0.125 vCPU`).
pub const MIN_VCPUS_MILLIS: u32 = 125;
/// Minimum and default requested/limit RAM in MiB (`256 MiB`).
pub const MIN_RAM_MIB: u64 = 256;
/// Default ephemeral disk request in MiB (`10 GiB`).
pub const DEFAULT_DISK_MIB: u64 = 10_240;
/// Default fixed capacity of the core-owned per-job raw observation ring buffer.
pub const DEFAULT_MAX_OBSERVATIONS: usize = 64;

/// Basis-point denominator (`100.00%`).
pub const BPS_SCALE: u64 = 10_000;

/// Validation error returned by [`JobPlacementConstraints::validate`].
#[derive(Clone, Debug, PartialEq)]
pub enum ConstraintError {
    VcpusBelowMinimum { requested: u32, min: u32 },
    VcpusLimitBelowRequested { requested: u32, limit: u32 },
    RamBelowMinimum { requested: u64, min: u64 },
    RamLimitBelowRequested { requested: u64, limit: u64 },
    SensitiveCannotBurst,
    InvalidCpuPerfScore(f32),
    GpuCountWithoutKind(u16),
    EmptyRegion,
}

impl fmt::Display for ConstraintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VcpusBelowMinimum { requested, min } => {
                write!(f, "vcpus_requested_millis {requested} below minimum {min}")
            }
            Self::VcpusLimitBelowRequested { requested, limit } => write!(
                f,
                "vcpus_limit_millis {limit} below vcpus_requested_millis {requested}"
            ),
            Self::RamBelowMinimum { requested, min } => {
                write!(f, "ram_requested_mib {requested} below minimum {min}")
            }
            Self::RamLimitBelowRequested { requested, limit } => write!(
                f,
                "ram_limit_mib {limit} below ram_requested_mib {requested}"
            ),
            Self::SensitiveCannotBurst => {
                write!(
                    f,
                    "sensitive jobs must be non-bursting (limit == requested)"
                )
            }
            Self::InvalidCpuPerfScore(score) => {
                write!(
                    f,
                    "min_cpu_perf_score must be finite and >= 0.0, got {score}"
                )
            }
            Self::GpuCountWithoutKind(count) => {
                write!(f, "gpu_count={count} requires gpu_kind or gpu_exact_class")
            }
            Self::EmptyRegion => write!(f, "region must not be empty"),
        }
    }
}

impl std::error::Error for ConstraintError {}

/// Rich job placement constraints for two-ledger bursting and hardware matching.
#[derive(Clone, Debug, PartialEq)]
pub struct JobPlacementConstraints {
    pub tier: JobTier,
    pub runtime: JobRuntime,
    pub restoring: bool,
    /// Guaranteed/baseline CPU in milli-vCPUs (`>= 125`).
    pub vcpus_requested_millis: u32,
    /// Burst ceiling CPU in milli-vCPUs (`>= vcpus_requested_millis`).
    pub vcpus_limit_millis: u32,
    /// Guaranteed/baseline RAM in MiB (`>= 256`).
    pub ram_requested_mib: u64,
    /// Burst ceiling RAM in MiB (`>= ram_requested_mib`).
    pub ram_limit_mib: u64,
    /// Required ephemeral disk in MiB (default `10_240` = 10 GiB).
    pub disk_mib: u64,
    pub arch: HostArch,
    /// Required CPU feature bitmask (must be a subset of worker `cpu_caps`).
    pub cpu_caps: u64,
    /// Minimum required single-core CPU performance score.
    pub min_cpu_perf_score: f32,
    /// Optional required GPU model identifier (e.g. `"h100"`, `"l40s"`).
    pub gpu_kind: Option<String>,
    /// Number of required GPUs (`0` for CPU-only jobs).
    pub gpu_count: u16,
    /// Optional exact GPU class required (e.g. for GPU snapshot restore).
    pub gpu_exact_class: Option<GpuClass>,
    /// Target scheduling region.
    pub region: String,
    /// When `true`, job must be non-bursting and placed exclusively onto
    /// `sensitive_numa_isolated` workers.
    pub sensitive: bool,
}

impl Default for JobPlacementConstraints {
    fn default() -> Self {
        Self {
            tier: JobTier::OnDemand,
            runtime: JobRuntime::Rvisor,
            restoring: false,
            vcpus_requested_millis: MIN_VCPUS_MILLIS,
            vcpus_limit_millis: MIN_VCPUS_MILLIS,
            ram_requested_mib: MIN_RAM_MIB,
            ram_limit_mib: MIN_RAM_MIB,
            disk_mib: DEFAULT_DISK_MIB,
            arch: HostArch::X86_64,
            cpu_caps: 0,
            min_cpu_perf_score: 0.0,
            gpu_kind: None,
            gpu_count: 0,
            gpu_exact_class: None,
            region: "us-east-1".to_string(),
            sensitive: false,
        }
    }
}

impl JobPlacementConstraints {
    /// Returns `true` when the job's CPU or RAM limit exceeds its requested baseline.
    #[inline]
    pub const fn is_bursting(&self) -> bool {
        self.vcpus_limit_millis > self.vcpus_requested_millis
            || self.ram_limit_mib > self.ram_requested_mib
    }

    /// Returns `true` if this job's tier reserves `guaranteed_free` capacity.
    #[inline]
    pub const fn consumes_guaranteed_ledger(&self) -> bool {
        match self.tier {
            JobTier::OnDemand => true,
            JobTier::Spot | JobTier::Batch => false,
        }
    }

    /// Returns a stable runtime tag using an exhaustive match over [`JobRuntime`].
    #[inline]
    pub const fn runtime_tag(&self) -> u8 {
        match self.runtime {
            JobRuntime::Rvisor => 0,
            JobRuntime::Bare => 1,
            JobRuntime::Vivid => 2,
        }
    }

    /// Validates all numeric bounds and the `sensitive` non-bursting invariant.
    pub fn validate(&self) -> Result<(), ConstraintError> {
        if self.vcpus_requested_millis < MIN_VCPUS_MILLIS {
            return Err(ConstraintError::VcpusBelowMinimum {
                requested: self.vcpus_requested_millis,
                min: MIN_VCPUS_MILLIS,
            });
        }
        if self.vcpus_limit_millis < self.vcpus_requested_millis {
            return Err(ConstraintError::VcpusLimitBelowRequested {
                requested: self.vcpus_requested_millis,
                limit: self.vcpus_limit_millis,
            });
        }
        if self.ram_requested_mib < MIN_RAM_MIB {
            return Err(ConstraintError::RamBelowMinimum {
                requested: self.ram_requested_mib,
                min: MIN_RAM_MIB,
            });
        }
        if self.ram_limit_mib < self.ram_requested_mib {
            return Err(ConstraintError::RamLimitBelowRequested {
                requested: self.ram_requested_mib,
                limit: self.ram_limit_mib,
            });
        }
        if self.sensitive && self.is_bursting() {
            return Err(ConstraintError::SensitiveCannotBurst);
        }
        if !self.min_cpu_perf_score.is_finite() || self.min_cpu_perf_score < 0.0 {
            return Err(ConstraintError::InvalidCpuPerfScore(
                self.min_cpu_perf_score,
            ));
        }
        if self.gpu_count > 0 && self.gpu_kind.is_none() && self.gpu_exact_class.is_none() {
            return Err(ConstraintError::GpuCountWithoutKind(self.gpu_count));
        }
        if self.region.is_empty() {
            return Err(ConstraintError::EmptyRegion);
        }
        // Exhaustive validation touchpoint for runtime and tier enums.
        let _runtime_ok = match self.runtime {
            JobRuntime::Rvisor | JobRuntime::Bare | JobRuntime::Vivid => true,
        };
        let _tier_ok = match self.tier {
            JobTier::OnDemand | JobTier::Spot | JobTier::Batch => true,
        };
        Ok(())
    }
}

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

/// Static + dynamic hardware profile of a worker tracked by [`WorkerCapacityLedger`].
#[derive(Clone, Debug, PartialEq)]
pub struct WorkerHardwareProfile {
    pub vivid: bool,
    pub vivid_partial_restore: bool,
    pub worker_id: WorkerId,
    pub arch: HostArch,
    pub cpu_caps: u64,
    pub cpu_perf_score: f32,
    pub gpu_kind: Option<String>,
    pub gpu_total: u16,
    pub region: String,
    pub reclaimable: bool,
    pub draining: bool,
    /// When `true`, this worker belongs to the predefined NUMA/chiplet-isolated
    /// pool reserved exclusively for non-bursting `sensitive` jobs.
    pub sensitive_numa_isolated: bool,
    pub allocatable_cpu_millis: u32,
    pub allocatable_ram_mib: u64,
    pub allocatable_disk_mib: u64,
}

/// Point-in-time snapshot of both capacity ledgers on a worker.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WorkerLedgerSnapshot {
    pub worker_id: WorkerId,
    pub guaranteed_free_cpu_millis: u32,
    pub guaranteed_free_ram_mib: u64,
    pub effective_free_cpu_millis: u32,
    pub effective_free_ram_mib: u64,
    pub disk_free_mib: u64,
    pub gpu_free: u16,
    pub active_jobs: usize,
    /// Maximum latest memory PSI `some avg10` across active jobs in basis points (`0..=10_000`).
    pub max_psi_mem_some_avg10_bps: u16,
    /// Maximum latest CPU PSI `some avg10` across active jobs in basis points (`0..=10_000`).
    pub max_psi_cpu_some_avg10_bps: u16,
}

impl WorkerLedgerSnapshot {
    /// PSI-penalized effective RAM headroom in MiB:
    /// `effective_free_ram_mib * (BPS_SCALE - max_psi_mem_some_avg10_bps) / BPS_SCALE`.
    #[inline]
    pub const fn psi_adjusted_free_ram_mib(&self) -> u64 {
        let psi = if (self.max_psi_mem_some_avg10_bps as u64) > BPS_SCALE {
            BPS_SCALE
        } else {
            self.max_psi_mem_some_avg10_bps as u64
        };
        self.effective_free_ram_mib.saturating_mul(BPS_SCALE - psi) / BPS_SCALE
    }

    /// PSI-penalized effective CPU headroom in milli-vCPUs:
    /// `effective_free_cpu_millis * (BPS_SCALE - max_psi_cpu_some_avg10_bps) / BPS_SCALE`.
    #[inline]
    pub const fn psi_adjusted_free_cpu_millis(&self) -> u32 {
        let psi = if (self.max_psi_cpu_some_avg10_bps as u64) > BPS_SCALE {
            BPS_SCALE
        } else {
            self.max_psi_cpu_some_avg10_bps as u64
        };
        ((self.effective_free_cpu_millis as u64).saturating_mul(BPS_SCALE - psi) / BPS_SCALE) as u32
    }
}

/// Reason a worker failed the non-overridable hard feasibility guardrail.
#[derive(Clone, Debug, PartialEq)]
pub enum FeasibilityReject {
    InvalidConstraints(ConstraintError),
    WorkerDraining,
    OnDemandOnReclaimableWorker,
    SensitiveRequiresIsolatedPool,
    NonSensitiveBlockedFromIsolatedPool,
    ArchMismatch {
        required: HostArch,
        actual: HostArch,
    },
    CpuCapsMissing {
        required: u64,
        actual: u64,
    },
    CpuPerfScoreTooLow {
        required: f32,
        actual: f32,
    },
    RegionMismatch {
        required: String,
        actual: String,
    },
    GpuMismatch,
    InsufficientGpu {
        required: u16,
        free: u16,
    },
    InsufficientDisk {
        required_mib: u64,
        free_mib: u64,
    },
    InsufficientGuaranteedCpu {
        required_millis: u32,
        free_millis: u32,
    },
    InsufficientGuaranteedRam {
        required_mib: u64,
        free_mib: u64,
    },
    InsufficientEffectiveCpu {
        required_millis: u32,
        free_millis: u32,
    },
    InsufficientEffectiveRam {
        required_mib: u64,
        free_mib: u64,
    },
    /// The worker cannot run this job or restore its snapshot.
    UnsupportedRuntime(JobRuntime),
}

/// Two-ledger capacity tracker for a single worker.
///
/// Maintains:
/// 1. **Guaranteed ledger**: `allocatable - sum(on_demand.requested)` (`Spot` and
///    `Batch` consume **0** guaranteed capacity).
/// 2. **Effective ledger**: `allocatable - sum(usage_estimator(job, now))` over all
///    placed jobs (accounting for both nested `warden` + `guest` cgroup RSS and
///    initial startup reservation weights before the first heartbeat).
#[derive(Clone, Debug, PartialEq)]
pub struct WorkerCapacityLedger {
    pub profile: WorkerHardwareProfile,
    jobs: BTreeMap<JobId, TrackedJobUsage>,
}

impl WorkerCapacityLedger {
    /// Creates an empty capacity ledger for `profile`.
    pub fn new(profile: WorkerHardwareProfile) -> Self {
        Self {
            profile,
            jobs: BTreeMap::new(),
        }
    }

    /// Returns the number of placed jobs currently tracked on this worker.
    #[inline]
    pub fn job_count(&self) -> usize {
        self.jobs.len()
    }

    /// Looks up a placed job's core-owned usage record.
    #[inline]
    pub fn job(&self, job_id: JobId) -> Option<&TrackedJobUsage> {
        self.jobs.get(&job_id)
    }

    /// Iterates all placed jobs in deterministic [`JobId`] order.
    #[inline]
    pub fn jobs(&self) -> impl Iterator<Item = (&JobId, &TrackedJobUsage)> {
        self.jobs.iter()
    }

    /// Guaranteed free CPU: `allocatable - sum(on_demand.vcpus_requested_millis)`.
    pub fn guaranteed_free_cpu_millis(&self) -> u32 {
        let used: u32 = self
            .jobs
            .values()
            .filter(|j| j.constraints.consumes_guaranteed_ledger())
            .fold(0u32, |acc, j| {
                acc.saturating_add(j.constraints.vcpus_requested_millis)
            });
        self.profile.allocatable_cpu_millis.saturating_sub(used)
    }

    /// Guaranteed free RAM: `allocatable - sum(on_demand.ram_requested_mib)`.
    pub fn guaranteed_free_ram_mib(&self) -> u64 {
        let used: u64 = self
            .jobs
            .values()
            .filter(|j| j.constraints.consumes_guaranteed_ledger())
            .fold(0u64, |acc, j| {
                acc.saturating_add(j.constraints.ram_requested_mib)
            });
        self.profile.allocatable_ram_mib.saturating_sub(used)
    }

    /// Free ephemeral disk in MiB across all placed jobs.
    pub fn disk_free_mib(&self) -> u64 {
        let used: u64 = self
            .jobs
            .values()
            .fold(0u64, |acc, j| acc.saturating_add(j.constraints.disk_mib));
        self.profile.allocatable_disk_mib.saturating_sub(used)
    }

    /// Free GPUs across all placed jobs.
    pub fn gpu_free(&self) -> u16 {
        let used: u16 = self
            .jobs
            .values()
            .fold(0u16, |acc, j| acc.saturating_add(j.constraints.gpu_count));
        self.profile.gpu_total.saturating_sub(used)
    }

    /// Computes both guaranteed and effective free capacity using `estimator`.
    pub fn snapshot(
        &self,
        estimator: &dyn UsageEstimator,
        now_unix_ms: u64,
    ) -> WorkerLedgerSnapshot {
        let mut eff_cpu_used = 0u32;
        let mut eff_ram_used = 0u64;
        let mut max_psi_mem = 0u16;
        let mut max_psi_cpu = 0u16;
        for job in self.jobs.values() {
            let est = estimator.estimate(job, now_unix_ms);
            eff_cpu_used = eff_cpu_used.saturating_add(est.cpu_millis);
            eff_ram_used = eff_ram_used.saturating_add(est.ram_mib);
            if let Some(latest) = job.observations.latest() {
                max_psi_mem = max_psi_mem.max(latest.psi_mem_some_avg10_bps.min(BPS_SCALE as u16));
                max_psi_cpu = max_psi_cpu.max(latest.psi_cpu_some_avg10_bps.min(BPS_SCALE as u16));
            }
        }
        WorkerLedgerSnapshot {
            worker_id: self.profile.worker_id,
            guaranteed_free_cpu_millis: self.guaranteed_free_cpu_millis(),
            guaranteed_free_ram_mib: self.guaranteed_free_ram_mib(),
            effective_free_cpu_millis: self
                .profile
                .allocatable_cpu_millis
                .saturating_sub(eff_cpu_used),
            effective_free_ram_mib: self
                .profile
                .allocatable_ram_mib
                .saturating_sub(eff_ram_used),
            disk_free_mib: self.disk_free_mib(),
            gpu_free: self.gpu_free(),
            active_jobs: self.jobs.len(),
            max_psi_mem_some_avg10_bps: max_psi_mem,
            max_psi_cpu_some_avg10_bps: max_psi_cpu,
        }
    }

    /// Non-overridable hard feasibility guardrail checking hardware constraints,
    /// `sensitive` NUMA pool isolation, and both capacity ledgers.
    pub fn check_hard_feasibility(
        &self,
        constraints: &JobPlacementConstraints,
        estimator: &dyn UsageEstimator,
        now_unix_ms: u64,
    ) -> Result<WorkerLedgerSnapshot, FeasibilityReject> {
        constraints
            .validate()
            .map_err(FeasibilityReject::InvalidConstraints)?;

        if self.profile.draining {
            return Err(FeasibilityReject::WorkerDraining);
        }

        match constraints.tier {
            JobTier::OnDemand => {
                if self.profile.reclaimable {
                    return Err(FeasibilityReject::OnDemandOnReclaimableWorker);
                }
            }
            JobTier::Spot | JobTier::Batch => {}
        }

        // Strict bidirectional isolation for `sensitive_numa_isolated` worker pool.
        if constraints.sensitive {
            if !self.profile.sensitive_numa_isolated {
                return Err(FeasibilityReject::SensitiveRequiresIsolatedPool);
            }
        } else if self.profile.sensitive_numa_isolated {
            return Err(FeasibilityReject::NonSensitiveBlockedFromIsolatedPool);
        }

        if self.profile.arch != constraints.arch {
            return Err(FeasibilityReject::ArchMismatch {
                required: constraints.arch,
                actual: self.profile.arch,
            });
        }
        if (self.profile.cpu_caps & constraints.cpu_caps) != constraints.cpu_caps {
            return Err(FeasibilityReject::CpuCapsMissing {
                required: constraints.cpu_caps,
                actual: self.profile.cpu_caps,
            });
        }
        if self.profile.cpu_perf_score.is_nan()
            || self.profile.cpu_perf_score < constraints.min_cpu_perf_score
        {
            return Err(FeasibilityReject::CpuPerfScoreTooLow {
                required: constraints.min_cpu_perf_score,
                actual: self.profile.cpu_perf_score,
            });
        }
        if self.profile.region != constraints.region {
            return Err(FeasibilityReject::RegionMismatch {
                required: constraints.region.clone(),
                actual: self.profile.region.clone(),
            });
        }

        let snap = self.snapshot(estimator, now_unix_ms);

        if constraints.gpu_count > 0 {
            if constraints.gpu_kind.is_some() && self.profile.gpu_kind != constraints.gpu_kind {
                return Err(FeasibilityReject::GpuMismatch);
            }
            if snap.gpu_free < constraints.gpu_count {
                return Err(FeasibilityReject::InsufficientGpu {
                    required: constraints.gpu_count,
                    free: snap.gpu_free,
                });
            }
        }

        if snap.disk_free_mib < constraints.disk_mib {
            return Err(FeasibilityReject::InsufficientDisk {
                required_mib: constraints.disk_mib,
                free_mib: snap.disk_free_mib,
            });
        }

        let initial = estimator.initial_effective_charge(constraints);
        match constraints.tier {
            JobTier::OnDemand => {
                if snap.guaranteed_free_cpu_millis < constraints.vcpus_requested_millis {
                    return Err(FeasibilityReject::InsufficientGuaranteedCpu {
                        required_millis: constraints.vcpus_requested_millis,
                        free_millis: snap.guaranteed_free_cpu_millis,
                    });
                }
                if snap.guaranteed_free_ram_mib < constraints.ram_requested_mib {
                    return Err(FeasibilityReject::InsufficientGuaranteedRam {
                        required_mib: constraints.ram_requested_mib,
                        free_mib: snap.guaranteed_free_ram_mib,
                    });
                }
                if snap.effective_free_cpu_millis < initial.cpu_millis {
                    return Err(FeasibilityReject::InsufficientEffectiveCpu {
                        required_millis: initial.cpu_millis,
                        free_millis: snap.effective_free_cpu_millis,
                    });
                }
                if snap.effective_free_ram_mib < initial.ram_mib {
                    return Err(FeasibilityReject::InsufficientEffectiveRam {
                        required_mib: initial.ram_mib,
                        free_mib: snap.effective_free_ram_mib,
                    });
                }
            }
            JobTier::Spot | JobTier::Batch => {
                // Spot and Batch take 0 `guaranteed_free` and check only `effective_free`.
                if snap.effective_free_cpu_millis < initial.cpu_millis {
                    return Err(FeasibilityReject::InsufficientEffectiveCpu {
                        required_millis: initial.cpu_millis,
                        free_millis: snap.effective_free_cpu_millis,
                    });
                }
                if snap.effective_free_ram_mib < initial.ram_mib {
                    return Err(FeasibilityReject::InsufficientEffectiveRam {
                        required_mib: initial.ram_mib,
                        free_mib: snap.effective_free_ram_mib,
                    });
                }
            }
        }

        crate::stages::check_runtime(
            constraints.runtime,
            constraints.restoring,
            self.profile.vivid,
            self.profile.vivid_partial_restore,
        )
        .map_err(|_| FeasibilityReject::UnsupportedRuntime(constraints.runtime))?;
        Ok(snap)
    }

    /// Places a job onto this worker after enforcing [`Self::check_hard_feasibility`].
    pub fn place_job(
        &mut self,
        job_id: JobId,
        constraints: JobPlacementConstraints,
        estimator: &dyn UsageEstimator,
        now_unix_ms: u64,
    ) -> Result<WorkerLedgerSnapshot, FeasibilityReject> {
        let _ = self.check_hard_feasibility(&constraints, estimator, now_unix_ms)?;
        self.jobs.insert(
            job_id,
            TrackedJobUsage::new(job_id, now_unix_ms, constraints),
        );
        Ok(self.snapshot(estimator, now_unix_ms))
    }

    /// Removes a job from this worker ledger.
    pub fn remove_job(&mut self, job_id: JobId) -> Option<TrackedJobUsage> {
        self.jobs.remove(&job_id)
    }

    /// Records a raw heartbeat observation for a placed job into the core-owned ring.
    /// Returns `true` if the job was found.
    pub fn record_heartbeat_observation(&mut self, job_id: JobId, obs: UsageObservation) -> bool {
        if let Some(job) = self.jobs.get_mut(&job_id) {
            job.record_observation(obs);
            true
        } else {
            false
        }
    }
}

/// Candidate job presented to [`WorkerOomCore`] under worker memory pressure.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct OomCandidate {
    pub job_id: JobId,
    pub tier: JobTier,
    pub runtime: JobRuntime,
    pub ram_requested_mib: u64,
    pub ram_limit_mib: u64,
    pub current_rss_mib: u64,
    pub warden_rss_mib: u64,
    pub guest_rss_mib: u64,
    pub psi_mem_some_avg10_bps: u16,
}

impl OomCandidate {
    /// Memory consumed above the job's requested baseline (`0` when not bursting).
    #[inline]
    pub const fn excess_over_requested_mib(&self) -> u64 {
        self.current_rss_mib.saturating_sub(self.ram_requested_mib)
    }

    /// Returns `true` if this candidate is a non-bursting `OnDemand` job
    /// (`tier == OnDemand && current_rss_mib <= ram_requested_mib`), which is
    /// strictly protected from OOM eviction whenever any bursting or `Spot`/`Batch`
    /// job exists on the worker.
    #[inline]
    pub const fn is_protected_on_demand(&self) -> bool {
        match self.tier {
            JobTier::OnDemand => self.current_rss_mib <= self.ram_requested_mib,
            JobTier::Spot | JobTier::Batch => false,
        }
    }
}

/// Input context for sans-I/O worker OOM victim selection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OomContext {
    pub worker_id: WorkerId,
    pub needed_reclaim_mib: u64,
    pub candidates: Vec<OomCandidate>,
}

impl OomContext {
    /// Returns `true` if at least one candidate is NOT a protected non-bursting
    /// `OnDemand` job (i.e. at least one bursting `OnDemand` or `Spot`/`Batch` exists).
    pub fn has_unprotected_candidate(&self) -> bool {
        self.candidates.iter().any(|c| !c.is_protected_on_demand())
    }
}

/// Non-overridable OOM guardrail (`#687` Section 5):
///
/// A non-bursting `OnDemand` job (`tier == OnDemand && current_rss_mib <= ram_requested_mib`)
/// is strictly protected from eviction whenever ANY bursting job or `Spot`/`Batch` job
/// exists on the worker. Even a custom OOM hook cannot override this guardrail.
pub fn is_oom_eviction_allowed(ctx: &OomContext, victim_id: JobId) -> bool {
    let Some(victim) = ctx.candidates.iter().find(|c| c.job_id == victim_id) else {
        return false;
    };
    !(victim.is_protected_on_demand() && ctx.has_unprotected_candidate())
}

/// Configuration weights for [`WorkerOomCore`] tier-weighted `excess_over_requested` scoring.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct OomPolicyConfig {
    /// Weight per MiB of `excess_over_requested` for `JobTier::OnDemand`.
    pub on_demand_excess_weight: u64,
    /// Weight per MiB of `excess_over_requested` for `JobTier::Spot`.
    pub spot_excess_weight: u64,
    /// Weight per MiB of `excess_over_requested` for `JobTier::Batch`.
    pub batch_excess_weight: u64,
    /// Secondary weight per MiB of total RSS for `JobTier::Spot` (breaks ties
    /// when `excess == 0` without overpowering a heavily bursting `OnDemand` job).
    pub spot_base_rss_weight: u64,
    /// Secondary weight per MiB of total RSS for `JobTier::Batch`.
    pub batch_base_rss_weight: u64,
}

impl Default for OomPolicyConfig {
    fn default() -> Self {
        Self {
            on_demand_excess_weight: 100,
            spot_excess_weight: 150,
            batch_excess_weight: 200,
            spot_base_rss_weight: 1,
            batch_base_rss_weight: 2,
        }
    }
}

/// Selected OOM eviction victim with its deterministic score.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct OomEvictionDecision {
    pub job_id: JobId,
    pub score: u64,
    pub estimated_reclaim_mib: u64,
}

/// Sans-I/O worker OOM victim selector (`#687` Section 5).
///
/// Scores candidates by tier-weighted `excess_over_requested` (NOT hardcoded
/// spot-first) while strictly enforcing the non-overridable non-bursting
/// `OnDemand` protection guardrail and deterministic `(score desc, job_id asc)`
/// tie-breaking.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkerOomCore {
    pub config: OomPolicyConfig,
}

impl WorkerOomCore {
    pub const fn new(config: OomPolicyConfig) -> Self {
        Self { config }
    }

    /// Computes the deterministic tier-weighted eviction score for a candidate.
    pub const fn score_candidate(&self, c: &OomCandidate) -> u64 {
        let excess = c.excess_over_requested_mib();
        // Exhaustive match on runtime for safety hygiene.
        let _runtime_tag = match c.runtime {
            JobRuntime::Rvisor => 0u8,
            JobRuntime::Bare => 1u8,
            JobRuntime::Vivid => 2u8,
        };
        match c.tier {
            JobTier::OnDemand => excess.saturating_mul(self.config.on_demand_excess_weight),
            JobTier::Spot => excess
                .saturating_mul(self.config.spot_excess_weight)
                .saturating_add(
                    c.current_rss_mib
                        .saturating_mul(self.config.spot_base_rss_weight),
                ),
            JobTier::Batch => excess
                .saturating_mul(self.config.batch_excess_weight)
                .saturating_add(
                    c.current_rss_mib
                        .saturating_mul(self.config.batch_base_rss_weight),
                ),
        }
    }

    /// Selects a single eviction victim under memory pressure.
    ///
    /// Returns `None` if `ctx.needed_reclaim_mib == 0` or `ctx.candidates` is empty.
    pub fn select_eviction_victim(&self, ctx: &OomContext) -> Option<OomEvictionDecision> {
        if ctx.needed_reclaim_mib == 0 || ctx.candidates.is_empty() {
            return None;
        }
        let has_unprotected = ctx.has_unprotected_candidate();

        let mut best: Option<(u64, u64, JobId, u64)> = None;
        for c in &ctx.candidates {
            if has_unprotected && c.is_protected_on_demand() {
                continue;
            }
            let score = if has_unprotected {
                self.score_candidate(c)
            } else {
                // Emergency last resort: only protected non-bursting OnDemand jobs exist.
                c.current_rss_mib
            };
            let replace = match best {
                None => true,
                Some((best_score, _, best_id, _)) => {
                    score > best_score || (score == best_score && c.job_id < best_id)
                }
            };
            if replace {
                best = Some((score, c.current_rss_mib, c.job_id, c.current_rss_mib));
            }
        }

        best.map(|(score, _, job_id, reclaim)| OomEvictionDecision {
            job_id,
            score,
            estimated_reclaim_mib: reclaim,
        })
    }

    /// Selects an ordered sequence of eviction victims until at least
    /// `ctx.needed_reclaim_mib` is reclaimed (or no candidates remain).
    pub fn select_eviction_victims(&self, ctx: &OomContext) -> Vec<OomEvictionDecision> {
        if ctx.needed_reclaim_mib == 0 || ctx.candidates.is_empty() {
            return Vec::new();
        }
        let mut remaining = ctx.clone();
        let mut reclaimed = 0u64;
        let mut out = Vec::new();

        while reclaimed < ctx.needed_reclaim_mib && !remaining.candidates.is_empty() {
            remaining.needed_reclaim_mib = ctx.needed_reclaim_mib.saturating_sub(reclaimed);
            let Some(victim) = self.select_eviction_victim(&remaining) else {
                break;
            };
            reclaimed = reclaimed.saturating_add(victim.estimated_reclaim_mib);
            remaining.candidates.retain(|c| c.job_id != victim.job_id);
            out.push(victim);
        }
        out
    }
}
