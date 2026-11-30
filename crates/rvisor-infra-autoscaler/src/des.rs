//! Deterministic Discrete-Event Simulation (DES) backtester for regional fleet autoscaling
//! (architecture issue #687, Section 7).
//!
//! Executes the exact compiled sans-I/O [`AutoscalerCore`] over a single-threaded, seed-driven
//! discrete-event loop with zero wall-clock or OS randomness (`SplitMix64`), simulating cloud
//! provisioning latencies, per-AZ/class stockouts with cooldown, spot reclaim storms, region
//! blackouts, job arrivals/queues/completions, and A/B policy comparison.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use rvisor_protocol::{HostArch, JobTier};

use crate::fleet_cloud::{
    CapacityType, Clock, CloudDriver, CloudError, CloudInstance, CloudQuota, FleetLaunchRequest,
    FleetLaunchResult, InsufficientCapacityError, MachineCatalogEntry, ManualClock,
    ProviderInstanceState, QuotaLimit,
};
use crate::fleet_core::{
    AutoscalerCore, AutoscalerCoreConfig, AutoscalerFleetError, AutoscalerTickReport, DemandBucket,
    FleetDemandSnapshot, LeaseToken, TrackedWorker,
};
use crate::state_machine::{
    DrainReason, JobLifecycleState, RegionLifecycleState, WorkerLifecycleState,
};

const MS_PER_HOUR: u64 = 3_600_000;
const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Deterministic 64-bit SplitMix64 PRNG (zero OS/wall-clock entropy).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// Construct a new PRNG seeded with `seed`.
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Generate the next deterministic `u64`.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Generate a uniform integer in `[min_inclusive, max_inclusive]`.
    pub fn next_range_u64(&mut self, min_inclusive: u64, max_inclusive: u64) -> u64 {
        if min_inclusive >= max_inclusive {
            return min_inclusive;
        }
        let span = max_inclusive - min_inclusive;
        if span == u64::MAX {
            return self.next_u64();
        }
        min_inclusive + (self.next_u64() % (span + 1))
    }

    /// Generate a uniform basis-points value in `0..10_000`.
    pub fn next_bps(&mut self) -> u32 {
        (self.next_u64() % 10_000) as u32
    }

    /// Generate a uniform `f64` in `[0.0, 1.0)`.
    pub fn next_f64_unit(&mut self) -> f64 {
        // Use top 53 bits for exact IEEE-754 mantissa precision.
        let bits = self.next_u64() >> 11;
        (bits as f64) * (1.0 / ((1u64 << 53) as f64))
    }
}

/// Deterministic decision-stream hasher (FNV-1a mixed with SplitMix64 avalanche).
#[derive(Clone, Debug)]
struct StateHasher {
    hash: u64,
}

impl StateHasher {
    const fn new(seed: u64) -> Self {
        Self {
            hash: FNV1A_OFFSET_BASIS ^ seed,
        }
    }

    fn write_u64(&mut self, value: u64) {
        for byte in value.to_le_bytes() {
            self.hash ^= u64::from(byte);
            self.hash = self.hash.wrapping_mul(FNV1A_PRIME);
        }
    }

    fn write_str(&mut self, s: &str) {
        self.write_u64(s.len() as u64);
        for &byte in s.as_bytes() {
            self.hash ^= u64::from(byte);
            self.hash = self.hash.wrapping_mul(FNV1A_PRIME);
        }
    }

    fn finish(&self) -> u64 {
        let mut z = self.hash.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// Inclusive latency range in milliseconds sampled deterministically via [`SplitMix64`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LatencyRange {
    pub min_ms: u64,
    pub max_ms: u64,
}

impl LatencyRange {
    /// Construct a new inclusive latency range.
    pub const fn new(min_ms: u64, max_ms: u64) -> Self {
        Self { min_ms, max_ms }
    }

    /// Sample a deterministic duration from `rng`.
    pub fn sample(&self, rng: &mut SplitMix64) -> u64 {
        rng.next_range_u64(self.min_ms, self.max_ms)
    }
}

/// Per-instance-class provisioning latency, spot discount, and optional per-AZ capacity caps.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstanceClassProfile {
    pub catalog_entry: MachineCatalogEntry,
    /// Time from `launch_fleet` (`Provisioning`) to `Attesting`.
    pub provision_to_attest_ms: LatencyRange,
    /// Time from `Attesting` to `Joining`.
    pub attest_to_join_ms: LatencyRange,
    /// Time from `Joining` to `Active`.
    pub join_to_active_ms: LatencyRange,
    /// Spot hourly price as basis points of `catalog_entry.hourly_cost_micros` (e.g. `3500` = 35%).
    pub spot_price_bps_of_on_demand: u32,
    /// Optional per-AZ instance caps for this class (`az -> max concurrent instances`).
    pub az_capacity_caps: BTreeMap<String, u32>,
}

/// Cloud environment profile driving [`DesSimulator`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SimCloudProfile {
    pub region: String,
    pub availability_zones: Vec<String>,
    pub classes: Vec<InstanceClassProfile>,
    pub initial_quotas: CloudQuota,
    /// Default countdown between spot interruption notice and forced termination.
    pub spot_reclaim_notice_ms: u64,
    /// Cooldown window after a class/AZ stockout before retrying that pool.
    pub stockout_cooldown_ms: u64,
    /// Maximum queue wait time before a pending job is rejected / timed out.
    pub default_job_timeout_ms: u64,
    /// Maximum acceptable queue wait time for `OnDemand` jobs before counting an SLO breach.
    pub on_demand_slo_wait_ms: u64,
    /// Interval between periodic [`AutoscalerCore::step`] ticks.
    pub autoscaler_tick_interval_ms: u64,
    /// Optional initial warm `OnDemand` workers already `Active` at `t = 0`.
    pub initial_on_demand_workers: u32,
    /// Optional initial warm `Spot` workers already `Active` at `t = 0`.
    pub initial_spot_workers: u32,
}

impl SimCloudProfile {
    /// Production-like multi-class arm64/x86_64 cloud profile for canonical stress scenarios.
    pub fn default_production() -> Self {
        let region = "us-east-1".to_owned();
        let azs = vec![
            "us-east-1a".to_owned(),
            "us-east-1b".to_owned(),
            "us-east-1c".to_owned(),
        ];
        let classes = vec![
            InstanceClassProfile {
                catalog_entry: MachineCatalogEntry {
                    machine_type: "c7g.4xlarge".to_owned(),
                    arch: HostArch::Arm64,
                    cpu_millis: 16_000,
                    ram_mib: 32_768,
                    disk_mib: 204_800,
                    gpu_kind: None,
                    gpu_count: 0,
                    cpu_perf_score: 120,
                    numa_nodes: 1,
                    supports_spot: true,
                    supports_on_demand: true,
                    hourly_cost_micros: 580_000,
                },
                provision_to_attest_ms: LatencyRange::new(15_000, 30_000),
                attest_to_join_ms: LatencyRange::new(2_000, 5_000),
                join_to_active_ms: LatencyRange::new(1_000, 3_000),
                spot_price_bps_of_on_demand: 3_500,
                az_capacity_caps: BTreeMap::new(),
            },
            InstanceClassProfile {
                catalog_entry: MachineCatalogEntry {
                    machine_type: "m7g.4xlarge".to_owned(),
                    arch: HostArch::Arm64,
                    cpu_millis: 16_000,
                    ram_mib: 65_536,
                    disk_mib: 204_800,
                    gpu_kind: None,
                    gpu_count: 0,
                    cpu_perf_score: 115,
                    numa_nodes: 1,
                    supports_spot: true,
                    supports_on_demand: true,
                    hourly_cost_micros: 652_000,
                },
                provision_to_attest_ms: LatencyRange::new(18_000, 35_000),
                attest_to_join_ms: LatencyRange::new(2_000, 5_000),
                join_to_active_ms: LatencyRange::new(1_000, 3_000),
                spot_price_bps_of_on_demand: 3_800,
                az_capacity_caps: BTreeMap::new(),
            },
            InstanceClassProfile {
                catalog_entry: MachineCatalogEntry {
                    machine_type: "c7i.4xlarge".to_owned(),
                    arch: HostArch::X86_64,
                    cpu_millis: 16_000,
                    ram_mib: 32_768,
                    disk_mib: 204_800,
                    gpu_kind: None,
                    gpu_count: 0,
                    cpu_perf_score: 125,
                    numa_nodes: 1,
                    supports_spot: true,
                    supports_on_demand: true,
                    hourly_cost_micros: 714_000,
                },
                provision_to_attest_ms: LatencyRange::new(20_000, 40_000),
                attest_to_join_ms: LatencyRange::new(2_000, 6_000),
                join_to_active_ms: LatencyRange::new(1_000, 4_000),
                spot_price_bps_of_on_demand: 4_000,
                az_capacity_caps: BTreeMap::new(),
            },
        ];

        Self {
            region,
            availability_zones: azs,
            classes,
            initial_quotas: CloudQuota {
                on_demand: QuotaLimit::new(4_096, 256),
                spot: QuotaLimit::new(8_192, 512),
                per_family_on_demand: BTreeMap::new(),
                per_family_spot: BTreeMap::new(),
            },
            spot_reclaim_notice_ms: 120_000,
            stockout_cooldown_ms: 300_000,
            default_job_timeout_ms: 300_000,
            on_demand_slo_wait_ms: 60_000,
            autoscaler_tick_interval_ms: 15_000,
            initial_on_demand_workers: 2,
            initial_spot_workers: 2,
        }
    }

    fn catalog(&self) -> Vec<MachineCatalogEntry> {
        self.classes
            .iter()
            .map(|c| c.catalog_entry.clone())
            .collect()
    }

    fn class_by_name(&self, machine_type: &str) -> Option<&InstanceClassProfile> {
        self.classes
            .iter()
            .find(|c| c.catalog_entry.machine_type == machine_type)
    }

    fn hourly_cost_micros(&self, machine_type: &str, capacity_type: CapacityType) -> u64 {
        let Some(class) = self.class_by_name(machine_type) else {
            return 0;
        };
        let base = class.catalog_entry.hourly_cost_micros;
        if capacity_type == CapacityType::Spot {
            ((u128::from(base) * u128::from(class.spot_price_bps_of_on_demand)) / 10_000) as u64
        } else {
            base
        }
    }
}

/// External workload / fault event injected into [`DesSimulator`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TraceEvent {
    /// Simulation timestamp in milliseconds relative to `t = 0`.
    pub at_ms: u64,
    /// Event payload.
    pub kind: TraceEventKind,
}

impl TraceEvent {
    /// Construct a `JobArrival` trace event (defaulting to `HostArch::Arm64`).
    pub fn job_arrival(
        at_ms: u64,
        tier: JobTier,
        vcpus_millis: u64,
        ram_mib: u64,
        duration_ms: u64,
        sensitive: bool,
    ) -> Self {
        Self {
            at_ms,
            kind: TraceEventKind::JobArrival {
                tier,
                arch: HostArch::Arm64,
                vcpus_millis,
                ram_mib,
                duration_ms,
                sensitive,
            },
        }
    }

    /// Construct a `JobArrival` trace event with an explicit architecture.
    pub fn job_arrival_with_arch(
        at_ms: u64,
        tier: JobTier,
        arch: HostArch,
        vcpus_millis: u64,
        ram_mib: u64,
        duration_ms: u64,
        sensitive: bool,
    ) -> Self {
        Self {
            at_ms,
            kind: TraceEventKind::JobArrival {
                tier,
                arch,
                vcpus_millis,
                ram_mib,
                duration_ms,
                sensitive,
            },
        }
    }

    /// Construct a `SpotReclaimWave` trace event.
    pub fn spot_reclaim_wave(
        at_ms: u64,
        fraction_bps: u32,
        notice_ms: u64,
        availability_zone: Option<String>,
    ) -> Self {
        Self {
            at_ms,
            kind: TraceEventKind::SpotReclaimWave {
                fraction_bps,
                notice_ms,
                availability_zone,
            },
        }
    }

    /// Construct a `RegionBlackout` trace event.
    pub fn region_blackout(at_ms: u64, region: impl Into<String>, duration_ms: u64) -> Self {
        Self {
            at_ms,
            kind: TraceEventKind::RegionBlackout {
                region: region.into(),
                duration_ms,
            },
        }
    }

    /// Construct a `StockoutWindow` trace event.
    pub fn stockout_window(
        at_ms: u64,
        machine_type: impl Into<String>,
        capacity_type: CapacityType,
        availability_zone: Option<String>,
        duration_ms: u64,
        available_cap: u32,
    ) -> Self {
        Self {
            at_ms,
            kind: TraceEventKind::StockoutWindow {
                machine_type: machine_type.into(),
                capacity_type,
                availability_zone,
                duration_ms,
                available_cap,
            },
        }
    }
}

/// Typed workload and fault events for DES traces.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TraceEventKind {
    /// Arrival of a new job requiring placement and execution.
    JobArrival {
        tier: JobTier,
        arch: HostArch,
        vcpus_millis: u64,
        ram_mib: u64,
        duration_ms: u64,
        sensitive: bool,
    },
    /// Simultaneous spot reclaim notice wave affecting `fraction_bps` (0..=10_000) of spot workers.
    SpotReclaimWave {
        fraction_bps: u32,
        notice_ms: u64,
        availability_zone: Option<String>,
    },
    /// Full regional blackout lasting `duration_ms`.
    RegionBlackout { region: String, duration_ms: u64 },
    /// Temporary stockout or capacity cap on a `(machine_type, capacity_type)` (optionally per-AZ).
    StockoutWindow {
        machine_type: String,
        capacity_type: CapacityType,
        availability_zone: Option<String>,
        duration_ms: u64,
        available_cap: u32,
    },
}

/// Complete workload scenario bundled with its simulation horizon and cloud profile.
#[derive(Clone, Debug)]
pub struct WorkloadScenario {
    pub name: String,
    pub horizon_ms: u64,
    pub profile: SimCloudProfile,
    pub events: Vec<TraceEvent>,
}

impl WorkloadScenario {
    /// 24-hour compressed sinusoidal + lunch-spike diurnal traffic trace.
    ///
    /// Tests idle overhead, smooth scale-up into midday/lunch peaks, and clean scale-down
    /// overnight without thrashing.
    pub fn diurnal_traffic(seed: u64) -> Self {
        let mut rng = SplitMix64::new(seed ^ 0x4449_5552_4e41_4c31);
        let horizon_ms = 24 * MS_PER_HOUR;
        let profile = SimCloudProfile::default_production();
        let mut events = Vec::with_capacity(5_000);

        // Emit arrivals in 2-minute buckets across 24 hours (720 buckets).
        let bucket_ms = 120_000u64;
        let num_buckets = horizon_ms / bucket_ms;
        for b in 0..num_buckets {
            let bucket_start = b * bucket_ms;
            let hour = (bucket_start as f64) / (MS_PER_HOUR as f64);
            // Smooth sinusoidal baseline (trough at 03:00, peak at 15:00).
            let phase = ((hour - 9.0) / 24.0) * std::f64::consts::TAU;
            let diurnal = 0.5 * (1.0 + phase.sin());
            // Sharp lunch spike centered at 12:30 (width ~1h).
            let lunch_dx = (hour - 12.5) / 0.75;
            let lunch_spike = (-0.5 * lunch_dx * lunch_dx).exp();

            // Target arrivals per 2-minute bucket: 1 at trough, ~10 at afternoon peak, ~16 at lunch.
            let expected = 1.0 + 7.0 * diurnal + 8.0 * lunch_spike;
            let base_count = expected.floor() as u32;
            let frac = expected - f64::from(base_count);
            let extra = u32::from(rng.next_f64_unit() < frac);
            let count = base_count + extra;

            for _ in 0..count {
                let offset = rng.next_range_u64(0, bucket_ms - 1);
                let is_spot = rng.next_bps() < 5_500;
                let tier = if is_spot {
                    JobTier::Spot
                } else {
                    JobTier::OnDemand
                };
                let vcpus_millis = [1_000, 2_000, 4_000][(rng.next_u64() % 3) as usize];
                let ram_mib = vcpus_millis * 2;
                let duration_ms = rng.next_range_u64(60_000, 420_000);
                let sensitive = !is_spot;
                events.push(TraceEvent::job_arrival(
                    bucket_start + offset,
                    tier,
                    vcpus_millis,
                    ram_mib,
                    duration_ms,
                    sensitive,
                ));
            }
        }

        Self {
            name: "diurnal_traffic".to_owned(),
            horizon_ms,
            profile,
            events,
        }
    }

    /// Sudden 10x arrival surge testing warm-headroom absorption, fast provisioning, and p99 wait.
    pub fn burst_10x_spike(seed: u64) -> Self {
        let mut rng = SplitMix64::new(seed ^ 0x4255_5253_5431_3058);
        let horizon_ms = 2 * MS_PER_HOUR;
        let mut profile = SimCloudProfile::default_production();
        profile.autoscaler_tick_interval_ms = 10_000;
        profile.initial_on_demand_workers = 3;
        profile.initial_spot_workers = 2;

        let mut events = Vec::with_capacity(2_000);
        let bucket_ms = 30_000u64;
        let num_buckets = horizon_ms / bucket_ms;

        for b in 0..num_buckets {
            let bucket_start = b * bucket_ms;
            let minute = bucket_start / 60_000;
            // Baseline: 2 jobs per 30s. Surge (minutes 30..45): 20 jobs per 30s (10x).
            let count = if (30..45).contains(&minute) { 20 } else { 2 };
            for _ in 0..count {
                let offset = rng.next_range_u64(0, bucket_ms - 1);
                let is_spot = rng.next_bps() < 4_500;
                let tier = if is_spot {
                    JobTier::Spot
                } else {
                    JobTier::OnDemand
                };
                let vcpus_millis = [1_000, 2_000, 4_000][(rng.next_u64() % 3) as usize];
                let ram_mib = vcpus_millis * 2;
                let duration_ms = rng.next_range_u64(90_000, 240_000);
                events.push(TraceEvent::job_arrival(
                    bucket_start + offset,
                    tier,
                    vcpus_millis,
                    ram_mib,
                    duration_ms,
                    !is_spot,
                ));
            }
        }

        Self {
            name: "burst_10x_spike".to_owned(),
            horizon_ms,
            profile,
            events,
        }
    }

    /// Simultaneous reclaim wave across 40% of spot workers verifying graceful drain, replacement
    /// launch, and zero on-demand SLA violation.
    pub fn spot_reclaim_storm(seed: u64) -> Self {
        let mut rng = SplitMix64::new(seed ^ 0x5350_4f54_5354_4f52);
        let horizon_ms = 2 * MS_PER_HOUR;
        let mut profile = SimCloudProfile::default_production();
        profile.autoscaler_tick_interval_ms = 10_000;
        profile.initial_on_demand_workers = 4;
        profile.initial_spot_workers = 8;

        let mut events = Vec::with_capacity(1_500);
        let bucket_ms = 30_000u64;
        let num_buckets = horizon_ms / bucket_ms;

        for b in 0..num_buckets {
            let bucket_start = b * bucket_ms;
            // Steady mix: 2 OnDemand + 6 Spot per 30s to keep spot fleet heavily populated.
            for idx in 0..8u32 {
                let offset = rng.next_range_u64(0, bucket_ms - 1);
                let is_spot = idx >= 2;
                let tier = if is_spot {
                    JobTier::Spot
                } else {
                    JobTier::OnDemand
                };
                let vcpus_millis = 2_000;
                let ram_mib = 4_096;
                let duration_ms = rng.next_range_u64(180_000, 420_000);
                events.push(TraceEvent::job_arrival(
                    bucket_start + offset,
                    tier,
                    vcpus_millis,
                    ram_mib,
                    duration_ms,
                    !is_spot,
                ));
            }
        }

        // Simultaneous 40% spot reclaim storm at t = 30 min and t = 65 min.
        events.push(TraceEvent::spot_reclaim_wave(
            30 * 60_000,
            4_000,
            profile.spot_reclaim_notice_ms,
            None,
        ));
        events.push(TraceEvent::spot_reclaim_wave(
            65 * 60_000,
            4_000,
            profile.spot_reclaim_notice_ms,
            None,
        ));

        Self {
            name: "spot_reclaim_storm".to_owned(),
            horizon_ms,
            profile,
            events,
        }
    }

    /// Primary class stockout forcing [`AutoscalerCore`] fallback to secondary instance class / AZ
    /// with cooldown.
    pub fn az_stockout_fallback(seed: u64) -> Self {
        let mut rng = SplitMix64::new(seed ^ 0x5354_4f43_4b4f_5554);
        let horizon_ms = 2 * MS_PER_HOUR;
        let mut profile = SimCloudProfile::default_production();
        profile.autoscaler_tick_interval_ms = 10_000;
        profile.initial_on_demand_workers = 2;
        profile.initial_spot_workers = 1;

        let mut events = Vec::with_capacity(1_200);

        // Primary class `c7g.4xlarge` stocks out for both OnDemand and Spot from t=5m for 40m.
        events.push(TraceEvent::stockout_window(
            5 * 60_000,
            "c7g.4xlarge",
            CapacityType::OnDemand,
            None,
            40 * 60_000,
            0,
        ));
        events.push(TraceEvent::stockout_window(
            5 * 60_000,
            "c7g.4xlarge",
            CapacityType::Spot,
            None,
            40 * 60_000,
            0,
        ));

        let bucket_ms = 30_000u64;
        let num_buckets = horizon_ms / bucket_ms;
        for b in 0..num_buckets {
            let bucket_start = b * bucket_ms;
            let minute = bucket_start / 60_000;
            // Ramp up load during the stockout window (minutes 10..45) to force fallback launches.
            let count = if (10..45).contains(&minute) { 8 } else { 2 };
            for _ in 0..count {
                let offset = rng.next_range_u64(0, bucket_ms - 1);
                let is_spot = rng.next_bps() < 5_000;
                let tier = if is_spot {
                    JobTier::Spot
                } else {
                    JobTier::OnDemand
                };
                let vcpus_millis = 2_000;
                let ram_mib = 4_096;
                let duration_ms = rng.next_range_u64(150_000, 300_000);
                events.push(TraceEvent::job_arrival(
                    bucket_start + offset,
                    tier,
                    vcpus_millis,
                    ram_mib,
                    duration_ms,
                    !is_spot,
                ));
            }
        }

        Self {
            name: "az_stockout_fallback".to_owned(),
            horizon_ms,
            profile,
            events,
        }
    }
}

/// Deterministic scorecard & replay fingerprint produced by [`DesSimulator::run`].
#[derive(Clone, Debug, PartialEq)]
pub struct DesScorecard {
    pub simulated_duration_ms: u64,
    pub total_jobs: u64,
    pub admitted_jobs: u64,
    pub queued_jobs_p99_wait_ms: u64,
    pub rejected_or_timed_out_jobs: u64,
    pub on_demand_slo_breaches: u64,
    pub spot_reclaims: u64,
    pub stockout_events: u64,
    pub total_instance_hours: f64,
    pub total_cost_millicents: u64,
    pub mean_cpu_utilization_bps: u32,
    pub peak_workers: u32,
    pub scale_up_actions: u64,
    pub scale_down_actions: u64,
    /// Deterministic FNV-1a/SplitMix64 fingerprint of the entire simulation decision sequence.
    pub state_digest: u64,
    /// Total discrete events processed during the run.
    pub total_events_processed: u64,
    /// Number of fallback-class instances launched (instances whose machine type was not the
    /// cheapest matching class in the catalog).
    pub fallback_class_launches: u64,
}

/// Side-by-side A/B comparison of two [`AutoscalerCoreConfig`] policies on the same trace & seed.
#[derive(Clone, Debug, PartialEq)]
pub struct PolicyComparison {
    pub baseline: DesScorecard,
    pub candidate: DesScorecard,
    /// Cost delta in basis points (`(candidate - baseline) * 10_000 / baseline`).
    pub cost_delta_bps: i64,
    /// Cost delta in percent (`(candidate - baseline) / baseline * 100.0`).
    pub cost_delta_pct: f64,
    /// `candidate.queued_jobs_p99_wait_ms - baseline.queued_jobs_p99_wait_ms`.
    pub p99_wait_delta_ms: i64,
    /// `candidate.on_demand_slo_breaches - baseline.on_demand_slo_breaches`.
    pub slo_breach_delta: i64,
    /// `candidate.mean_cpu_utilization_bps - baseline.mean_cpu_utilization_bps`.
    pub utilization_delta_bps: i64,
    /// `candidate.peak_workers - baseline.peak_workers`.
    pub peak_workers_delta: i64,
}

/// Run two [`AutoscalerCoreConfig`] policies side-by-side on the exact same trace and seed.
pub fn compare_policies(
    profile: &SimCloudProfile,
    trace: &[TraceEvent],
    horizon_ms: u64,
    seed: u64,
    baseline_config: AutoscalerCoreConfig,
    candidate_config: AutoscalerCoreConfig,
) -> PolicyComparison {
    let mut base_sim = DesSimulator::new(profile.clone(), baseline_config, seed);
    let baseline = base_sim.run(trace, horizon_ms);

    let mut cand_sim = DesSimulator::new(profile.clone(), candidate_config, seed);
    let candidate = cand_sim.run(trace, horizon_ms);

    let base_cost = baseline.total_cost_millicents as i128;
    let cand_cost = candidate.total_cost_millicents as i128;
    let cost_diff = cand_cost - base_cost;
    let cost_delta_bps = if base_cost > 0 {
        ((cost_diff * 10_000) / base_cost) as i64
    } else {
        0
    };
    let cost_delta_pct = if base_cost > 0 {
        (cost_diff as f64 / base_cost as f64) * 100.0
    } else {
        0.0
    };

    PolicyComparison {
        p99_wait_delta_ms: candidate.queued_jobs_p99_wait_ms as i64
            - baseline.queued_jobs_p99_wait_ms as i64,
        slo_breach_delta: candidate.on_demand_slo_breaches as i64
            - baseline.on_demand_slo_breaches as i64,
        utilization_delta_bps: i64::from(candidate.mean_cpu_utilization_bps)
            - i64::from(baseline.mean_cpu_utilization_bps),
        peak_workers_delta: i64::from(candidate.peak_workers) - i64::from(baseline.peak_workers),
        cost_delta_bps,
        cost_delta_pct,
        baseline,
        candidate,
    }
}

// ---------------------------------------------------------------------------
// Internal DES Cloud Driver (implements `fleet_cloud::CloudDriver`)
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct DesCloudState {
    quotas: CloudQuota,
    instances: BTreeMap<String, CloudInstance>,
    next_seq: u64,
    /// Regional `(machine_type, capacity_type)` temporary capacity caps (stockout windows).
    regional_caps: BTreeMap<(String, CapacityType), u32>,
    /// Per-AZ `(az, machine_type, capacity_type)` temporary capacity caps.
    az_caps: BTreeMap<(String, String, CapacityType), u32>,
    /// Stockout cooldowns: `(machine_type, capacity_type) -> cooldown_until_ms`.
    stockout_cooldowns: BTreeMap<(String, CapacityType), u64>,
    /// Whether the region is currently in blackout.
    region_blackout: bool,
    /// Idempotency cache.
    idempotency_cache: BTreeMap<String, FleetLaunchResult>,
}

#[derive(Clone)]
struct DesCloudDriver {
    region: String,
    availability_zones: Vec<String>,
    catalog: Vec<MachineCatalogEntry>,
    static_az_caps: BTreeMap<(String, String), u32>,
    stockout_cooldown_ms: u64,
    clock: Arc<ManualClock>,
    state: Arc<Mutex<DesCloudState>>,
}

impl DesCloudDriver {
    fn new(profile: &SimCloudProfile, clock: Arc<ManualClock>) -> Self {
        let mut static_az_caps = BTreeMap::new();
        for class in &profile.classes {
            for (az, &cap) in &class.az_capacity_caps {
                static_az_caps.insert((az.clone(), class.catalog_entry.machine_type.clone()), cap);
            }
        }
        Self {
            region: profile.region.clone(),
            availability_zones: profile.availability_zones.clone(),
            catalog: profile.catalog(),
            static_az_caps,
            stockout_cooldown_ms: profile.stockout_cooldown_ms,
            clock,
            state: Arc::new(Mutex::new(DesCloudState {
                quotas: profile.initial_quotas.clone(),
                instances: BTreeMap::new(),
                next_seq: 1,
                regional_caps: BTreeMap::new(),
                az_caps: BTreeMap::new(),
                stockout_cooldowns: BTreeMap::new(),
                region_blackout: false,
                idempotency_cache: BTreeMap::new(),
            })),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, DesCloudState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn catalog_entry(&self, machine_type: &str) -> Option<&MachineCatalogEntry> {
        self.catalog
            .iter()
            .find(|entry| entry.machine_type == machine_type)
    }

    fn set_stockout_cap(
        &self,
        machine_type: String,
        capacity_type: CapacityType,
        availability_zone: Option<String>,
        available_cap: u32,
    ) {
        let mut guard = self.lock_state();
        if let Some(az) = availability_zone {
            guard
                .az_caps
                .insert((az, machine_type, capacity_type), available_cap);
        } else {
            guard
                .regional_caps
                .insert((machine_type, capacity_type), available_cap);
        }
    }

    fn clear_stockout_cap(
        &self,
        machine_type: &str,
        capacity_type: CapacityType,
        availability_zone: Option<&str>,
    ) {
        let mut guard = self.lock_state();
        if let Some(az) = availability_zone {
            guard
                .az_caps
                .remove(&(az.to_owned(), machine_type.to_owned(), capacity_type));
        } else {
            guard
                .regional_caps
                .remove(&(machine_type.to_owned(), capacity_type));
        }
        guard
            .stockout_cooldowns
            .remove(&(machine_type.to_owned(), capacity_type));
    }

    fn set_region_blackout(&self, blackout: bool) {
        self.lock_state().region_blackout = blackout;
    }

    fn set_instance_state(&self, instance_id: &str, state: ProviderInstanceState) {
        let mut guard = self.lock_state();
        if let Some(inst) = guard.instances.get_mut(instance_id) {
            inst.provider_state = state;
        }
    }

    fn seed_initial_instance(
        &self,
        machine_type: &str,
        capacity_type: CapacityType,
        now_ms: u64,
    ) -> Option<CloudInstance> {
        if self.availability_zones.is_empty() {
            return None;
        }
        let entry = self.catalog_entry(machine_type)?.clone();
        let mut guard = self.lock_state();
        let seq = guard.next_seq;
        guard.next_seq = guard.next_seq.saturating_add(1);
        let az = self.availability_zones[(seq as usize) % self.availability_zones.len()].clone();
        let instance_id = format!("des-{}-{seq:06}", self.region);
        guard.quotas.consume(&entry, capacity_type, 1);
        let inst = CloudInstance {
            instance_id: instance_id.clone(),
            machine_type: entry.machine_type,
            capacity_type,
            region: self.region.clone(),
            availability_zone: az,
            provider_state: ProviderInstanceState::Running,
            launched_at_unix_ms: now_ms,
            worker_id: Some(format!("worker-{seq:06}")),
            labels: BTreeMap::new(),
        };
        guard.instances.insert(instance_id, inst.clone());
        Some(inst)
    }

    fn force_terminate_instance(&self, instance_id: &str) {
        let mut guard = self.lock_state();
        let release_info = guard.instances.get_mut(instance_id).and_then(|inst| {
            if inst.provider_state == ProviderInstanceState::Terminated {
                None
            } else {
                inst.provider_state = ProviderInstanceState::Terminated;
                Some((inst.machine_type.clone(), inst.capacity_type))
            }
        });
        if let Some((machine_type, capacity_type)) = release_info
            && let Some(entry) = self.catalog_entry(&machine_type)
        {
            guard.quotas.release(entry, capacity_type, 1);
        }
    }
}

impl CloudDriver for DesCloudDriver {
    fn provider(&self) -> &str {
        "des-simulated"
    }

    fn region(&self) -> &str {
        self.region.as_str()
    }

    fn list_instances(&self) -> Result<Vec<CloudInstance>, CloudError> {
        Ok(self.lock_state().instances.values().cloned().collect())
    }

    fn catalog(&self) -> &[MachineCatalogEntry] {
        &self.catalog
    }

    fn quotas(&self) -> Result<CloudQuota, CloudError> {
        Ok(self.lock_state().quotas.clone())
    }

    fn launch_fleet(&self, req: &FleetLaunchRequest) -> Result<FleetLaunchResult, CloudError> {
        if req.region != self.region {
            return Err(CloudError::RegionMismatch {
                expected: self.region.clone(),
                actual: req.region.clone(),
            });
        }
        if req.target_count == 0 {
            return Err(CloudError::InvalidRequest(
                "target_count must be > 0".to_owned(),
            ));
        }
        if req.candidate_machine_types.is_empty() {
            return Err(CloudError::InvalidRequest(
                "candidate_machine_types must not be empty".to_owned(),
            ));
        }
        if self.availability_zones.is_empty() {
            return Err(CloudError::InvalidRequest(
                "no availability zones configured".to_owned(),
            ));
        }

        let mut guard = self.lock_state();
        if guard.region_blackout {
            return Err(CloudError::ProviderUnavailable(format!(
                "region `{}` is in blackout",
                self.region
            )));
        }

        if !req.idempotency_token.is_empty()
            && let Some(cached) = guard.idempotency_cache.get(&req.idempotency_token)
        {
            return Ok(cached.clone());
        }

        let now_ms = self.clock.now_unix_ms();
        let mut remaining = req.target_count;
        let mut launched = Vec::new();
        let mut insufficient_capacity = Vec::new();

        for mt in &req.candidate_machine_types {
            if remaining == 0 {
                break;
            }
            let Some(entry) = self.catalog_entry(mt) else {
                return Err(CloudError::UnknownMachineType(mt.clone()));
            };
            if !entry.supports_capacity(req.capacity_type) {
                insufficient_capacity.push(InsufficientCapacityError {
                    machine_type: mt.clone(),
                    capacity_type: req.capacity_type,
                    reason: format!("unsupported capacity type {:?}", req.capacity_type),
                });
                continue;
            }

            let pool_key = (mt.clone(), req.capacity_type);
            if let Some(&cooldown_until) = guard.stockout_cooldowns.get(&pool_key)
                && now_ms < cooldown_until
            {
                // Still in stockout cooldown; skip straight to fallback candidate.
                continue;
            }

            let quota_cap = guard.quotas.max_launchable(entry, req.capacity_type);
            if quota_cap == 0 {
                insufficient_capacity.push(InsufficientCapacityError {
                    machine_type: mt.clone(),
                    capacity_type: req.capacity_type,
                    reason: "quota exhausted".to_owned(),
                });
                continue;
            }

            let regional_cap = guard
                .regional_caps
                .get(&pool_key)
                .copied()
                .unwrap_or(u32::MAX);
            if regional_cap == 0 {
                guard
                    .stockout_cooldowns
                    .insert(pool_key, now_ms.saturating_add(self.stockout_cooldown_ms));
                insufficient_capacity.push(InsufficientCapacityError {
                    machine_type: mt.clone(),
                    capacity_type: req.capacity_type,
                    reason: "regional stockout".to_owned(),
                });
                continue;
            }

            let mut to_launch_here = remaining.min(quota_cap).min(regional_cap);
            let mut launched_for_mt = 0u32;

            while to_launch_here > 0 {
                // Pick an AZ round-robin that has capacity for this class.
                let start_idx = (guard.next_seq as usize) % self.availability_zones.len();
                let mut chosen_az: Option<String> = None;
                for offset in 0..self.availability_zones.len() {
                    let az = &self.availability_zones
                        [(start_idx + offset) % self.availability_zones.len()];
                    let dyn_cap = guard
                        .az_caps
                        .get(&(az.clone(), mt.clone(), req.capacity_type))
                        .copied()
                        .unwrap_or(u32::MAX);
                    if dyn_cap == 0 {
                        continue;
                    }
                    if let Some(&static_cap) = self.static_az_caps.get(&(az.clone(), mt.clone())) {
                        let live_in_az = guard
                            .instances
                            .values()
                            .filter(|i| {
                                i.provider_state != ProviderInstanceState::Terminated
                                    && i.availability_zone == *az
                                    && i.machine_type == *mt
                            })
                            .count() as u32;
                        if live_in_az >= static_cap {
                            continue;
                        }
                    }
                    chosen_az = Some(az.clone());
                    break;
                }

                let Some(az) = chosen_az else {
                    guard.stockout_cooldowns.insert(
                        pool_key.clone(),
                        now_ms.saturating_add(self.stockout_cooldown_ms),
                    );
                    insufficient_capacity.push(InsufficientCapacityError {
                        machine_type: mt.clone(),
                        capacity_type: req.capacity_type,
                        reason: "all AZs at capacity cap".to_owned(),
                    });
                    break;
                };

                if let Some(cap) =
                    guard
                        .az_caps
                        .get_mut(&(az.clone(), mt.clone(), req.capacity_type))
                {
                    *cap = cap.saturating_sub(1);
                }

                let seq = guard.next_seq;
                guard.next_seq = guard.next_seq.saturating_add(1);
                let instance_id = format!("des-{}-{seq:06}", self.region);
                let inst = CloudInstance {
                    instance_id: instance_id.clone(),
                    machine_type: mt.clone(),
                    capacity_type: req.capacity_type,
                    region: self.region.clone(),
                    availability_zone: az,
                    provider_state: ProviderInstanceState::Pending,
                    launched_at_unix_ms: now_ms,
                    worker_id: Some(format!("worker-{seq:06}")),
                    labels: BTreeMap::new(),
                };
                guard.instances.insert(instance_id, inst.clone());
                launched.push(inst);
                launched_for_mt = launched_for_mt.saturating_add(1);
                to_launch_here = to_launch_here.saturating_sub(1);
            }

            if launched_for_mt > 0 {
                guard
                    .quotas
                    .consume(entry, req.capacity_type, launched_for_mt);
                if let Some(cap) = guard.regional_caps.get_mut(&pool_key) {
                    *cap = cap.saturating_sub(launched_for_mt);
                }
                remaining = remaining.saturating_sub(launched_for_mt);
            }
        }

        let result = FleetLaunchResult {
            launched,
            insufficient_capacity,
        };
        if !req.idempotency_token.is_empty() {
            guard
                .idempotency_cache
                .insert(req.idempotency_token.clone(), result.clone());
        }
        Ok(result)
    }

    fn terminate_instances(&self, ids: &[String]) -> Result<Vec<String>, CloudError> {
        let mut guard = self.lock_state();
        let mut terminated = Vec::new();
        for id in ids {
            let release_info = guard.instances.get_mut(id).and_then(|inst| {
                if inst.provider_state == ProviderInstanceState::Terminated {
                    None
                } else {
                    inst.provider_state = ProviderInstanceState::Terminated;
                    Some((inst.machine_type.clone(), inst.capacity_type))
                }
            });
            if let Some((machine_type, capacity_type)) = release_info {
                if let Some(entry) = self.catalog_entry(&machine_type) {
                    guard.quotas.release(entry, capacity_type, 1);
                }
                terminated.push(id.clone());
            }
        }
        Ok(terminated)
    }
}

// ---------------------------------------------------------------------------
// Discrete Event Queue Types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
struct DesEvent {
    at_ms: u64,
    seq: u64,
    kind: DesEventKind,
}

impl Ord for DesEvent {
    fn cmp(&self, other: &Self) -> Ordering {
        self.at_ms
            .cmp(&other.at_ms)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

impl PartialOrd for DesEvent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum DesEventKind {
    AutoscalerTick,
    Trace(TraceEventKind),
    WorkerStateAdvance {
        instance_id: String,
        next_state: WorkerLifecycleState,
    },
    JobComplete {
        job_id: u64,
        attempt: u32,
    },
    JobQueueTimeout {
        job_id: u64,
    },
    SpotTerminate {
        instance_id: String,
    },
    StockoutEnd {
        machine_type: String,
        capacity_type: CapacityType,
        availability_zone: Option<String>,
    },
    RegionBlackoutEnd {
        region: String,
    },
}

#[derive(Clone, Debug)]
struct SimJob {
    tier: JobTier,
    arch: HostArch,
    vcpus_millis: u64,
    ram_mib: u64,
    remaining_duration_ms: u64,
    arrived_at_ms: u64,
    started_at_ms: Option<u64>,
    last_started_at_ms: Option<u64>,
    placement_attempt: u32,
    sensitive: bool,
    lifecycle: JobLifecycleState,
    assigned_worker: Option<String>,
    slo_breached: bool,
}

#[derive(Clone, Debug)]
struct SimWorkerRuntime {
    machine_type: String,
    arch: HostArch,
    capacity_type: CapacityType,
    availability_zone: String,
    total_cpu_millis: u64,
    total_ram_mib: u64,
    used_cpu_millis: u64,
    used_ram_mib: u64,
    hourly_cost_micros: u64,
    running_jobs: Vec<u64>,
    live_for_billing: bool,
    active_for_util: bool,
}

const fn arch_rank(arch: HostArch) -> u8 {
    match arch {
        HostArch::Arm64 => 0,
        HostArch::X86_64 => 1,
    }
}

/// Pure, single-threaded, seed-driven discrete-event simulator over [`AutoscalerCore`].
pub struct DesSimulator {
    profile: SimCloudProfile,
    clock: Arc<ManualClock>,
    driver: DesCloudDriver,
    core: AutoscalerCore<DesCloudDriver, Arc<ManualClock>>,
    rng: SplitMix64,
    hasher: StateHasher,
    queue: BinaryHeap<Reverse<DesEvent>>,
    next_event_seq: u64,
    next_job_id: u64,
    region_state: RegionLifecycleState,

    // Runtime state mirrored for fast O(1) accounting and placement.
    workers: BTreeMap<String, SimWorkerRuntime>,
    jobs: BTreeMap<u64, SimJob>,
    pending_queue: VecDeque<u64>,
    cheapest_class_by_arch: BTreeMap<u8, String>,

    // Time-weighted accounting integrators.
    last_accounting_ms: u64,
    total_instance_ms: u128,
    total_cost_micro_ms: u128,
    total_active_cpu_ms: u128,
    total_used_cpu_ms: u128,

    // Scorecard counters.
    total_jobs: u64,
    admitted_jobs: u64,
    rejected_or_timed_out_jobs: u64,
    on_demand_slo_breaches: u64,
    spot_reclaims: u64,
    stockout_events: u64,
    peak_workers: u32,
    scale_up_actions: u64,
    scale_down_actions: u64,
    fallback_class_launches: u64,
    total_events_processed: u64,
    wait_samples_ms: Vec<u64>,
}

impl DesSimulator {
    /// Construct a new deterministic simulator driving `AutoscalerCore` with `config` and `seed`.
    pub fn new(profile: SimCloudProfile, config: AutoscalerCoreConfig, seed: u64) -> Self {
        let clock = Arc::new(ManualClock::new(0));
        let driver = DesCloudDriver::new(&profile, Arc::clone(&clock));
        let core = AutoscalerCore::new(driver.clone(), Arc::clone(&clock), config);

        let mut cheapest_class_by_arch: BTreeMap<u8, (u64, String)> = BTreeMap::new();
        for class in &profile.classes {
            let entry = &class.catalog_entry;
            let key = arch_rank(entry.arch);
            let replace = match cheapest_class_by_arch.get(&key) {
                None => true,
                Some((cost, name)) => {
                    entry.hourly_cost_micros < *cost
                        || (entry.hourly_cost_micros == *cost && entry.machine_type < *name)
                }
            };
            if replace {
                cheapest_class_by_arch
                    .insert(key, (entry.hourly_cost_micros, entry.machine_type.clone()));
            }
        }
        let cheapest_class_by_arch = cheapest_class_by_arch
            .into_iter()
            .map(|(arch, (_, mt))| (arch, mt))
            .collect();

        Self {
            profile,
            clock,
            driver,
            core,
            rng: SplitMix64::new(seed),
            hasher: StateHasher::new(seed),
            queue: BinaryHeap::new(),
            next_event_seq: 1,
            next_job_id: 1,
            region_state: RegionLifecycleState::Active,
            workers: BTreeMap::new(),
            jobs: BTreeMap::new(),
            pending_queue: VecDeque::new(),
            cheapest_class_by_arch,
            last_accounting_ms: 0,
            total_instance_ms: 0,
            total_cost_micro_ms: 0,
            total_active_cpu_ms: 0,
            total_used_cpu_ms: 0,
            total_jobs: 0,
            admitted_jobs: 0,
            rejected_or_timed_out_jobs: 0,
            on_demand_slo_breaches: 0,
            spot_reclaims: 0,
            stockout_events: 0,
            peak_workers: 0,
            scale_up_actions: 0,
            scale_down_actions: 0,
            fallback_class_launches: 0,
            total_events_processed: 0,
            wait_samples_ms: Vec::new(),
        }
    }

    /// Read-only view of all tracked workers inside the underlying [`AutoscalerCore`].
    pub fn tracked_workers(&self) -> &BTreeMap<String, TrackedWorker> {
        self.core.workers()
    }

    /// Run a [`WorkloadScenario`] to completion and return its [`DesScorecard`].
    pub fn run_scenario(
        scenario: &WorkloadScenario,
        config: AutoscalerCoreConfig,
        seed: u64,
    ) -> DesScorecard {
        let mut sim = Self::new(scenario.profile.clone(), config, seed);
        sim.run(&scenario.events, scenario.horizon_ms)
    }

    /// Execute `trace` up to `horizon_ms` and return the deterministic [`DesScorecard`].
    pub fn run(&mut self, trace: &[TraceEvent], horizon_ms: u64) -> DesScorecard {
        self.seed_initial_fleet();

        // Schedule all trace events within horizon.
        for ev in trace {
            if ev.at_ms <= horizon_ms {
                self.push_event(ev.at_ms, DesEventKind::Trace(ev.kind.clone()));
            }
        }

        // Schedule first autoscaler tick.
        let tick_interval = self.profile.autoscaler_tick_interval_ms.max(1);
        if tick_interval <= horizon_ms {
            self.push_event(tick_interval, DesEventKind::AutoscalerTick);
        }

        while let Some(Reverse(event)) = self.queue.pop() {
            if event.at_ms > horizon_ms {
                break;
            }
            self.advance_accounting_to(event.at_ms);
            self.clock.set(event.at_ms);
            self.total_events_processed = self.total_events_processed.saturating_add(1);
            self.hasher.write_u64(event.at_ms);
            self.hasher.write_u64(event.seq);

            match event.kind {
                DesEventKind::AutoscalerTick => {
                    self.handle_autoscaler_tick(event.at_ms, horizon_ms);
                }
                DesEventKind::Trace(trace_kind) => {
                    self.handle_trace_event(event.at_ms, trace_kind);
                }
                DesEventKind::WorkerStateAdvance {
                    instance_id,
                    next_state,
                } => {
                    self.handle_worker_state_advance(event.at_ms, &instance_id, next_state);
                }
                DesEventKind::JobComplete { job_id, attempt } => {
                    self.handle_job_complete(event.at_ms, job_id, attempt);
                }
                DesEventKind::JobQueueTimeout { job_id } => {
                    self.handle_job_timeout(event.at_ms, job_id);
                }
                DesEventKind::SpotTerminate { instance_id } => {
                    self.handle_spot_terminate(event.at_ms, &instance_id);
                }
                DesEventKind::StockoutEnd {
                    machine_type,
                    capacity_type,
                    availability_zone,
                } => {
                    self.driver.clear_stockout_cap(
                        &machine_type,
                        capacity_type,
                        availability_zone.as_deref(),
                    );
                    self.hasher.write_u64(0x5002);
                    self.hasher.write_str(&machine_type);
                }
                DesEventKind::RegionBlackoutEnd { region } => {
                    self.handle_region_blackout_end(event.at_ms, &region);
                }
            }
        }

        // Advance final accounting to horizon.
        self.advance_accounting_to(horizon_ms);
        self.clock.set(horizon_ms);

        self.build_scorecard(horizon_ms)
    }

    fn push_event(&mut self, at_ms: u64, kind: DesEventKind) {
        let seq = self.next_event_seq;
        self.next_event_seq = self.next_event_seq.saturating_add(1);
        self.queue.push(Reverse(DesEvent { at_ms, seq, kind }));
    }

    fn lease_at(&self, now_ms: u64) -> LeaseToken {
        LeaseToken {
            owner_id: "des-autoscaler-0".to_owned(),
            region: self.profile.region.clone(),
            fencing_token: 1,
            expires_at_unix_ms: now_ms.saturating_add(60_000),
        }
    }

    fn seed_initial_fleet(&mut self) {
        let Some(default_class) = self.profile.classes.first().cloned() else {
            return;
        };
        let mt = default_class.catalog_entry.machine_type.clone();
        let mut seeded_ids = Vec::new();

        for _ in 0..self.profile.initial_on_demand_workers {
            if let Some(inst) = self
                .driver
                .seed_initial_instance(&mt, CapacityType::OnDemand, 0)
            {
                seeded_ids.push(inst);
            }
        }
        for _ in 0..self.profile.initial_spot_workers {
            if let Some(inst) = self
                .driver
                .seed_initial_instance(&mt, CapacityType::Spot, 0)
            {
                seeded_ids.push(inst);
            }
        }

        if seeded_ids.is_empty() {
            return;
        }

        let lease = self.lease_at(0);
        let _ = self.core.reconcile_startup(&lease);

        for inst in seeded_ids {
            // Reconcile adopted Running instances as Joining; promote them to Active at t=0.
            let _ = self
                .core
                .transition_worker(&inst.instance_id, WorkerLifecycleState::Active);
            self.register_worker_runtime(&inst, true);
        }
        self.update_peak_workers();
    }

    fn register_worker_runtime(&mut self, inst: &CloudInstance, is_active: bool) {
        let Some(class) = self.profile.class_by_name(&inst.machine_type) else {
            return;
        };
        let entry = &class.catalog_entry;
        let hourly_cost = self
            .profile
            .hourly_cost_micros(&inst.machine_type, inst.capacity_type);
        self.workers.insert(
            inst.instance_id.clone(),
            SimWorkerRuntime {
                machine_type: inst.machine_type.clone(),
                arch: entry.arch,
                capacity_type: inst.capacity_type,
                availability_zone: inst.availability_zone.clone(),
                total_cpu_millis: u64::from(entry.cpu_millis),
                total_ram_mib: u64::from(entry.ram_mib),
                used_cpu_millis: 0,
                used_ram_mib: 0,
                hourly_cost_micros: hourly_cost,
                running_jobs: Vec::new(),
                live_for_billing: true,
                active_for_util: is_active,
            },
        );
    }

    fn advance_accounting_to(&mut self, now_ms: u64) {
        if now_ms <= self.last_accounting_ms {
            return;
        }
        let dt = u128::from(now_ms - self.last_accounting_ms);
        self.last_accounting_ms = now_ms;

        let mut live_count = 0u128;
        let mut cost_rate_micros = 0u128;
        let mut active_cpu = 0u128;
        let mut used_cpu = 0u128;

        for w in self.workers.values() {
            if w.live_for_billing {
                live_count += 1;
                cost_rate_micros += u128::from(w.hourly_cost_micros);
            }
            if w.active_for_util {
                active_cpu += u128::from(w.total_cpu_millis);
                used_cpu += u128::from(w.used_cpu_millis);
            }
        }

        self.total_instance_ms += live_count * dt;
        self.total_cost_micro_ms += cost_rate_micros * dt;
        self.total_active_cpu_ms += active_cpu * dt;
        self.total_used_cpu_ms += used_cpu * dt;
    }

    fn update_peak_workers(&mut self) {
        let live = self.workers.values().filter(|w| w.live_for_billing).count() as u32;
        if live > self.peak_workers {
            self.peak_workers = live;
        }
    }

    fn handle_trace_event(&mut self, now_ms: u64, kind: TraceEventKind) {
        match kind {
            TraceEventKind::JobArrival {
                tier,
                arch,
                vcpus_millis,
                ram_mib,
                duration_ms,
                sensitive,
            } => {
                self.handle_job_arrival(
                    now_ms,
                    tier,
                    arch,
                    vcpus_millis,
                    ram_mib,
                    duration_ms,
                    sensitive,
                );
            }
            TraceEventKind::SpotReclaimWave {
                fraction_bps,
                notice_ms,
                availability_zone,
            } => {
                self.handle_spot_reclaim_wave(
                    now_ms,
                    fraction_bps,
                    notice_ms,
                    availability_zone.as_deref(),
                );
            }
            TraceEventKind::RegionBlackout {
                region,
                duration_ms,
            } => {
                self.handle_region_blackout_start(now_ms, region, duration_ms);
            }
            TraceEventKind::StockoutWindow {
                machine_type,
                capacity_type,
                availability_zone,
                duration_ms,
                available_cap,
            } => {
                self.hasher.write_u64(0x5001);
                self.hasher.write_str(&machine_type);
                self.hasher.write_u64(u64::from(available_cap));
                self.driver.set_stockout_cap(
                    machine_type.clone(),
                    capacity_type,
                    availability_zone.clone(),
                    available_cap,
                );
                self.push_event(
                    now_ms.saturating_add(duration_ms),
                    DesEventKind::StockoutEnd {
                        machine_type,
                        capacity_type,
                        availability_zone,
                    },
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_job_arrival(
        &mut self,
        now_ms: u64,
        tier: JobTier,
        arch: HostArch,
        vcpus_millis: u64,
        ram_mib: u64,
        duration_ms: u64,
        sensitive: bool,
    ) {
        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.saturating_add(1);
        self.total_jobs = self.total_jobs.saturating_add(1);

        let mut job = SimJob {
            tier,
            arch,
            vcpus_millis,
            ram_mib,
            remaining_duration_ms: duration_ms.max(1),
            arrived_at_ms: now_ms,
            started_at_ms: None,
            last_started_at_ms: None,
            placement_attempt: 0,
            sensitive,
            lifecycle: JobLifecycleState::Pending,
            assigned_worker: None,
            slo_breached: false,
        };

        self.hasher.write_u64(0x1001);
        self.hasher.write_u64(job_id);
        self.hasher.write_u64(vcpus_millis);

        if self.region_state.is_blackout() {
            if let Ok(next) = job
                .lifecycle
                .try_transition(JobLifecycleState::RegionBlackout)
            {
                job.lifecycle = next;
            }
            if !tier.is_reclaimable() && sensitive {
                job.slo_breached = true;
                self.on_demand_slo_breaches = self.on_demand_slo_breaches.saturating_add(1);
            }
            self.jobs.insert(job_id, job);
            self.pending_queue.push_back(job_id);
            self.push_event(
                now_ms.saturating_add(self.profile.default_job_timeout_ms),
                DesEventKind::JobQueueTimeout { job_id },
            );
            return;
        }

        self.jobs.insert(job_id, job);
        if !self.try_place_job(now_ms, job_id) {
            self.pending_queue.push_back(job_id);
            self.push_event(
                now_ms.saturating_add(self.profile.default_job_timeout_ms),
                DesEventKind::JobQueueTimeout { job_id },
            );
        }
    }

    fn try_place_job(&mut self, now_ms: u64, job_id: u64) -> bool {
        if !self.region_state.accepts_new_placements() {
            return false;
        }
        let Some(job) = self.jobs.get(&job_id) else {
            return false;
        };
        if job.lifecycle != JobLifecycleState::Pending {
            return false;
        }
        let tier = job.tier;
        let arch = job.arch;
        let need_cpu = job.vcpus_millis;
        let need_ram = job.ram_mib;

        // Select best-fit active worker deterministically.
        // CRITICAL INVARIANT: OnDemand jobs NEVER land on reclaimable (Spot) workers.
        let mut best: Option<(u8, u64, String)> = None;
        for (id, w) in &self.workers {
            let Some(tracked) = self.core.worker(id) else {
                continue;
            };
            if !tracked.lifecycle.accepts_placements() {
                continue;
            }
            if w.arch != arch {
                continue;
            }
            if !tier.is_reclaimable() && w.capacity_type.is_reclaimable() {
                continue;
            }
            let avail_cpu = w.total_cpu_millis.saturating_sub(w.used_cpu_millis);
            let avail_ram = w.total_ram_mib.saturating_sub(w.used_ram_mib);
            if avail_cpu < need_cpu || avail_ram < need_ram {
                continue;
            }

            // Reclaimable jobs prefer Spot workers (rank 0) over OnDemand overflow (rank 1).
            let cap_rank = if tier.is_reclaimable() {
                u8::from(!w.capacity_type.is_reclaimable())
            } else {
                0
            };
            let rem_cpu = avail_cpu - need_cpu;
            let candidate = (cap_rank, rem_cpu, id.clone());
            if best.as_ref().is_none_or(|cur| candidate < *cur) {
                best = Some(candidate);
            }
        }

        let Some((_, _, worker_id)) = best else {
            return false;
        };

        // Sanity assertion enforcing the non-reclaimable isolation invariant.
        let worker_cap = self.workers[&worker_id].capacity_type;
        assert!(
            tier.is_reclaimable() || !worker_cap.is_reclaimable(),
            "DES invariant violation: OnDemand job {job_id} placed on reclaimable worker {worker_id}"
        );

        let Some(job_mut) = self.jobs.get_mut(&job_id) else {
            return false;
        };
        let Ok(placed) = job_mut.lifecycle.try_transition(JobLifecycleState::Placed) else {
            return false;
        };
        let Ok(running) = placed.try_transition(JobLifecycleState::Running) else {
            return false;
        };
        job_mut.lifecycle = running;
        job_mut.assigned_worker = Some(worker_id.clone());
        job_mut.placement_attempt = job_mut.placement_attempt.saturating_add(1);
        job_mut.last_started_at_ms = Some(now_ms);
        let attempt = job_mut.placement_attempt;
        let first_admission = job_mut.started_at_ms.is_none();
        if first_admission {
            let wait_ms = now_ms.saturating_sub(job_mut.arrived_at_ms);
            job_mut.started_at_ms = Some(now_ms);
            self.admitted_jobs = self.admitted_jobs.saturating_add(1);
            self.wait_samples_ms.push(wait_ms);
            if !tier.is_reclaimable()
                && job_mut.sensitive
                && wait_ms > self.profile.on_demand_slo_wait_ms
                && !job_mut.slo_breached
            {
                job_mut.slo_breached = true;
                self.on_demand_slo_breaches = self.on_demand_slo_breaches.saturating_add(1);
            }
        }
        let duration = job_mut.remaining_duration_ms;

        if let Some(w) = self.workers.get_mut(&worker_id) {
            w.used_cpu_millis = w.used_cpu_millis.saturating_add(need_cpu);
            w.used_ram_mib = w.used_ram_mib.saturating_add(need_ram);
            w.running_jobs.push(job_id);
            let _ = self.core.update_worker_load(
                &worker_id,
                w.running_jobs.len() as u32,
                w.used_cpu_millis,
                w.used_ram_mib,
                0,
                0,
            );
        }

        self.hasher.write_u64(0x1002);
        self.hasher.write_u64(job_id);
        self.hasher.write_str(&worker_id);

        self.push_event(
            now_ms.saturating_add(duration),
            DesEventKind::JobComplete { job_id, attempt },
        );
        true
    }

    fn drain_pending_queue(&mut self, now_ms: u64) {
        if !self.region_state.accepts_new_placements() || self.pending_queue.is_empty() {
            return;
        }
        let mut remaining = VecDeque::with_capacity(self.pending_queue.len());
        while let Some(job_id) = self.pending_queue.pop_front() {
            let still_pending = self
                .jobs
                .get(&job_id)
                .is_some_and(|j| j.lifecycle == JobLifecycleState::Pending);
            if !still_pending {
                continue;
            }
            if !self.try_place_job(now_ms, job_id) {
                remaining.push_back(job_id);
            }
        }
        self.pending_queue = remaining;
    }

    fn handle_job_complete(&mut self, now_ms: u64, job_id: u64, attempt: u32) {
        let Some(job) = self.jobs.get_mut(&job_id) else {
            return;
        };
        if job.lifecycle != JobLifecycleState::Running || job.placement_attempt != attempt {
            return;
        }
        let Ok(exited) = job.lifecycle.try_transition(JobLifecycleState::Exited) else {
            return;
        };
        job.lifecycle = exited;
        job.remaining_duration_ms = 0;
        let worker_id = job.assigned_worker.take();
        let cpu = job.vcpus_millis;
        let ram = job.ram_mib;

        if let Some(wid) = worker_id
            && let Some(w) = self.workers.get_mut(&wid)
        {
            w.used_cpu_millis = w.used_cpu_millis.saturating_sub(cpu);
            w.used_ram_mib = w.used_ram_mib.saturating_sub(ram);
            if let Some(pos) = w.running_jobs.iter().position(|&id| id == job_id) {
                w.running_jobs.swap_remove(pos);
            }
            let _ = self.core.update_worker_load(
                &wid,
                w.running_jobs.len() as u32,
                w.used_cpu_millis,
                w.used_ram_mib,
                0,
                0,
            );
        }

        self.hasher.write_u64(0x1003);
        self.hasher.write_u64(job_id);
        self.jobs.remove(&job_id);

        self.drain_pending_queue(now_ms);
    }

    fn handle_job_timeout(&mut self, now_ms: u64, job_id: u64) {
        let Some(job) = self.jobs.get_mut(&job_id) else {
            return;
        };
        if !matches!(
            job.lifecycle,
            JobLifecycleState::Pending | JobLifecycleState::RegionBlackout
        ) {
            return;
        }
        if let Ok(cancelled) = job.lifecycle.try_transition(JobLifecycleState::Cancelled) {
            job.lifecycle = cancelled;
        }
        self.rejected_or_timed_out_jobs = self.rejected_or_timed_out_jobs.saturating_add(1);
        if !job.tier.is_reclaimable() && !job.slo_breached {
            job.slo_breached = true;
            self.on_demand_slo_breaches = self.on_demand_slo_breaches.saturating_add(1);
        }
        self.hasher.write_u64(0x1004);
        self.hasher.write_u64(job_id);
        self.hasher.write_u64(now_ms);
        self.jobs.remove(&job_id);
    }

    fn handle_worker_state_advance(
        &mut self,
        now_ms: u64,
        instance_id: &str,
        next_state: WorkerLifecycleState,
    ) {
        if self
            .core
            .transition_worker(instance_id, next_state)
            .is_err()
        {
            return;
        }
        self.hasher.write_u64(0x2001);
        self.hasher.write_str(instance_id);

        match next_state {
            WorkerLifecycleState::Attesting => {
                self.driver
                    .set_instance_state(instance_id, ProviderInstanceState::Running);
                if let Some(mt) = self
                    .workers
                    .get(instance_id)
                    .map(|w| w.machine_type.clone())
                    && let Some(class) = self.profile.class_by_name(&mt)
                {
                    let delay = class.attest_to_join_ms.sample(&mut self.rng);
                    self.push_event(
                        now_ms.saturating_add(delay),
                        DesEventKind::WorkerStateAdvance {
                            instance_id: instance_id.to_owned(),
                            next_state: WorkerLifecycleState::Joining,
                        },
                    );
                }
            }
            WorkerLifecycleState::Joining => {
                if let Some(mt) = self
                    .workers
                    .get(instance_id)
                    .map(|w| w.machine_type.clone())
                    && let Some(class) = self.profile.class_by_name(&mt)
                {
                    let delay = class.join_to_active_ms.sample(&mut self.rng);
                    self.push_event(
                        now_ms.saturating_add(delay),
                        DesEventKind::WorkerStateAdvance {
                            instance_id: instance_id.to_owned(),
                            next_state: WorkerLifecycleState::Active,
                        },
                    );
                }
            }
            WorkerLifecycleState::Active => {
                if let Some(w) = self.workers.get_mut(instance_id) {
                    w.active_for_util = true;
                }
                self.drain_pending_queue(now_ms);
            }
            _ => {}
        }
    }

    fn handle_spot_reclaim_wave(
        &mut self,
        now_ms: u64,
        fraction_bps: u32,
        notice_ms: u64,
        availability_zone: Option<&str>,
    ) {
        let active_spot: Vec<String> = self
            .workers
            .iter()
            .filter_map(|(id, w)| {
                if !w.capacity_type.is_reclaimable() {
                    return None;
                }
                if let Some(az) = availability_zone
                    && w.availability_zone != az
                {
                    return None;
                }
                let tracked = self.core.worker(id)?;
                if tracked.lifecycle == WorkerLifecycleState::Active {
                    Some(id.clone())
                } else {
                    None
                }
            })
            .collect();

        if active_spot.is_empty() || fraction_bps == 0 {
            return;
        }

        let target_count = (((active_spot.len() as u64) * u64::from(fraction_bps.min(10_000)))
            .div_ceil(10_000)) as usize;
        let target_count = target_count.max(1).min(active_spot.len());
        let deadline_ms = now_ms.saturating_add(notice_ms.max(1));

        self.hasher.write_u64(0x3001);
        self.hasher.write_u64(target_count as u64);

        for id in active_spot.into_iter().take(target_count) {
            if self
                .core
                .on_spot_interruption_notice(&id, deadline_ms)
                .is_err()
            {
                continue;
            }
            self.spot_reclaims = self.spot_reclaims.saturating_add(1);
            self.hasher.write_str(&id);

            // Gracefully evacuate running jobs on this spot worker back to Pending for re-placement.
            let evacuated_jobs = if let Some(w) = self.workers.get_mut(&id) {
                w.active_for_util = false;
                w.used_cpu_millis = 0;
                w.used_ram_mib = 0;
                std::mem::take(&mut w.running_jobs)
            } else {
                Vec::new()
            };

            let _ = self.core.update_worker_load(&id, 0, 0, 0, 0, 0);

            for job_id in evacuated_jobs {
                if let Some(job) = self.jobs.get_mut(&job_id)
                    && job.lifecycle == JobLifecycleState::Running
                {
                    // Running -> Stopping -> Stopped -> Pending
                    if let Ok(s1) = job.lifecycle.try_transition(JobLifecycleState::Stopping)
                        && let Ok(s2) = s1.try_transition(JobLifecycleState::Stopped)
                        && let Ok(s3) = s2.try_transition(JobLifecycleState::Pending)
                    {
                        if let Some(started) = job.last_started_at_ms.take() {
                            let elapsed = now_ms.saturating_sub(started);
                            job.remaining_duration_ms =
                                job.remaining_duration_ms.saturating_sub(elapsed).max(1);
                        }
                        job.lifecycle = s3;
                        job.assigned_worker = None;
                        self.pending_queue.push_front(job_id);
                    }
                }
            }

            // Schedule hard cloud termination at the spot reclaim deadline.
            self.push_event(
                deadline_ms,
                DesEventKind::SpotTerminate {
                    instance_id: id.clone(),
                },
            );
        }

        // Immediately try to re-place evacuated jobs on remaining healthy capacity.
        self.drain_pending_queue(now_ms);
    }

    fn handle_spot_terminate(&mut self, now_ms: u64, instance_id: &str) {
        self.driver.force_terminate_instance(instance_id);
        if let Some(tracked) = self.core.worker(instance_id)
            && !tracked.lifecycle.is_terminal()
        {
            let target = if tracked.lifecycle == WorkerLifecycleState::Terminating {
                WorkerLifecycleState::Terminated
            } else {
                WorkerLifecycleState::Lost
            };
            let _ = self.core.transition_worker(instance_id, target);
        }
        if let Some(w) = self.workers.get_mut(instance_id) {
            w.live_for_billing = false;
            w.active_for_util = false;
        }
        self.hasher.write_u64(0x3002);
        self.hasher.write_str(instance_id);
        self.hasher.write_u64(now_ms);
    }

    fn handle_region_blackout_start(&mut self, now_ms: u64, region: String, duration_ms: u64) {
        if region != self.profile.region {
            return;
        }
        if let Ok(next) = self
            .region_state
            .try_transition(RegionLifecycleState::Blackout)
        {
            self.region_state = next;
        }
        self.driver.set_region_blackout(true);
        self.hasher.write_u64(0x4001);
        self.hasher.write_str(&region);
        self.push_event(
            now_ms.saturating_add(duration_ms),
            DesEventKind::RegionBlackoutEnd { region },
        );
    }

    fn handle_region_blackout_end(&mut self, now_ms: u64, region: &str) {
        if region != self.profile.region {
            return;
        }
        if let Ok(rec) = self
            .region_state
            .try_transition(RegionLifecycleState::Recovering)
            && let Ok(active) = rec.try_transition(RegionLifecycleState::Active)
        {
            self.region_state = active;
        }
        self.driver.set_region_blackout(false);
        // Move any blackout-stalled jobs back to Pending.
        for job in self.jobs.values_mut() {
            if job.lifecycle == JobLifecycleState::RegionBlackout
                && let Ok(pending) = job.lifecycle.try_transition(JobLifecycleState::Pending)
            {
                job.lifecycle = pending;
            }
        }
        self.hasher.write_u64(0x4002);
        self.hasher.write_str(region);
        self.drain_pending_queue(now_ms);
    }

    fn build_demand_snapshot(&self) -> FleetDemandSnapshot {
        struct DemandAccum {
            tier: JobTier,
            arch: HostArch,
            count: u32,
            cpu_millis: u64,
            ram_mib: u64,
        }

        let mut passive_map: BTreeMap<(u8, u8), DemandAccum> = BTreeMap::new();
        let mut pending_map: BTreeMap<(u8, u8), DemandAccum> = BTreeMap::new();

        let tier_key = |t: JobTier| -> u8 {
            match t {
                JobTier::OnDemand => 0,
                JobTier::Spot => 1,
                JobTier::Batch => 2,
            }
        };

        for job in self.jobs.values() {
            let k = (tier_key(job.tier), arch_rank(job.arch));
            let target = match job.lifecycle {
                JobLifecycleState::Running | JobLifecycleState::Placed => &mut passive_map,
                JobLifecycleState::Pending => &mut pending_map,
                _ => continue,
            };
            let e = target.entry(k).or_insert(DemandAccum {
                tier: job.tier,
                arch: job.arch,
                count: 0,
                cpu_millis: 0,
                ram_mib: 0,
            });
            e.count = e.count.saturating_add(1);
            e.cpu_millis = e.cpu_millis.saturating_add(job.vcpus_millis);
            e.ram_mib = e.ram_mib.saturating_add(job.ram_mib);
        }

        let passive = passive_map
            .into_values()
            .map(|a| DemandBucket::cpu(a.tier, a.arch, a.count, a.cpu_millis, a.ram_mib, 0))
            .collect();
        let pending_waiting = pending_map
            .into_values()
            .map(|a| DemandBucket::cpu(a.tier, a.arch, a.count, a.cpu_millis, a.ram_mib, 0))
            .collect();

        FleetDemandSnapshot {
            passive,
            pending_waiting,
        }
    }

    fn handle_autoscaler_tick(&mut self, now_ms: u64, horizon_ms: u64) {
        let demand = self.build_demand_snapshot();
        let lease = self.lease_at(now_ms);

        match self.core.step(&lease, &demand) {
            Ok(report) => self.apply_tick_report(now_ms, report),
            Err(AutoscalerFleetError::Cloud(CloudError::ProviderUnavailable(_))) => {
                // Expected during RegionBlackout.
                self.hasher.write_u64(0x6000);
            }
            Err(_) => {
                self.hasher.write_u64(0x6fff);
            }
        }

        let next_tick = now_ms.saturating_add(self.profile.autoscaler_tick_interval_ms.max(1));
        if next_tick <= horizon_ms {
            self.push_event(next_tick, DesEventKind::AutoscalerTick);
        }
    }

    fn apply_tick_report(&mut self, now_ms: u64, report: AutoscalerTickReport) {
        self.hasher.write_u64(0x6001);
        self.hasher.write_u64(report.tick_seq);
        self.hasher.write_u64(report.launched.len() as u64);
        self.hasher.write_u64(report.drains_started.len() as u64);
        self.hasher
            .write_u64(report.terminations_confirmed.len() as u64);

        for inst in &report.launched {
            self.scale_up_actions = self.scale_up_actions.saturating_add(1);
            self.register_worker_runtime(inst, false);
            if let Some(class) = self.profile.class_by_name(&inst.machine_type) {
                let arch_key = arch_rank(class.catalog_entry.arch);
                if self
                    .cheapest_class_by_arch
                    .get(&arch_key)
                    .is_some_and(|primary| primary != &inst.machine_type)
                {
                    self.fallback_class_launches = self.fallback_class_launches.saturating_add(1);
                }
                let delay = class.provision_to_attest_ms.sample(&mut self.rng);
                self.push_event(
                    now_ms.saturating_add(delay),
                    DesEventKind::WorkerStateAdvance {
                        instance_id: inst.instance_id.clone(),
                        next_state: WorkerLifecycleState::Attesting,
                    },
                );
            }
            self.hasher.write_str(&inst.instance_id);
            self.hasher.write_str(&inst.machine_type);
        }

        for ice in &report.insufficient_capacity {
            self.stockout_events = self.stockout_events.saturating_add(1);
            self.hasher.write_u64(0x6002);
            self.hasher.write_str(&ice.machine_type);
        }

        for drain in &report.drains_started {
            if drain.reason == DrainReason::IdleScaleDown {
                self.scale_down_actions = self.scale_down_actions.saturating_add(1);
            }
            if let Some(w) = self.workers.get_mut(&drain.instance_id) {
                w.active_for_util = false;
            }
            self.hasher.write_u64(0x6003);
            self.hasher.write_str(&drain.instance_id);
        }

        for term_id in &report.terminations_confirmed {
            if let Some(w) = self.workers.get_mut(term_id) {
                w.live_for_billing = false;
                w.active_for_util = false;
            }
            self.hasher.write_u64(0x6004);
            self.hasher.write_str(term_id);
        }

        self.update_peak_workers();
    }

    fn build_scorecard(&mut self, horizon_ms: u64) -> DesScorecard {
        self.wait_samples_ms.sort_unstable();
        let queued_jobs_p99_wait_ms = if self.wait_samples_ms.is_empty() {
            0
        } else {
            let idx = ((self.wait_samples_ms.len() * 99) / 100).min(self.wait_samples_ms.len() - 1);
            self.wait_samples_ms[idx]
        };

        let total_instance_hours = (self.total_instance_ms as f64) / (MS_PER_HOUR as f64);
        // 1 millicent = 10 micro-dollars; total_cost_micro_ms is (micro-dollars/hr) * ms.
        let total_cost_millicents = (self.total_cost_micro_ms / (u128::from(MS_PER_HOUR) * 10))
            .try_into()
            .unwrap_or(u64::MAX);

        let mean_cpu_utilization_bps = (self.total_used_cpu_ms * 10_000)
            .checked_div(self.total_active_cpu_ms)
            .map_or(0, |v| v.min(10_000) as u32);

        // Mix final summary into digest.
        self.hasher.write_u64(self.total_jobs);
        self.hasher.write_u64(self.admitted_jobs);
        self.hasher.write_u64(queued_jobs_p99_wait_ms);
        self.hasher.write_u64(total_cost_millicents);
        self.hasher.write_u64(u64::from(mean_cpu_utilization_bps));

        DesScorecard {
            simulated_duration_ms: horizon_ms,
            total_jobs: self.total_jobs,
            admitted_jobs: self.admitted_jobs,
            queued_jobs_p99_wait_ms,
            rejected_or_timed_out_jobs: self.rejected_or_timed_out_jobs,
            on_demand_slo_breaches: self.on_demand_slo_breaches,
            spot_reclaims: self.spot_reclaims,
            stockout_events: self.stockout_events,
            total_instance_hours,
            total_cost_millicents,
            mean_cpu_utilization_bps,
            peak_workers: self.peak_workers,
            scale_up_actions: self.scale_up_actions,
            scale_down_actions: self.scale_down_actions,
            state_digest: self.hasher.finish(),
            total_events_processed: self.total_events_processed,
            fallback_class_launches: self.fallback_class_launches,
        }
    }
}
