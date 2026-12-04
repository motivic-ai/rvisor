//! Cloud profile, workload scenario, and trace event types for DES backtesting.

use std::collections::BTreeMap;

use rvisor_protocol::{HostArch, JobTier};

use super::rng::SplitMix64;
use crate::fleet_cloud::{CapacityType, CloudQuota, MachineCatalogEntry, QuotaLimit};

pub(crate) const MS_PER_HOUR: u64 = 3_600_000;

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
#[derive(Clone, Debug, PartialEq)]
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
#[derive(Clone, Debug, PartialEq)]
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
                catalog_entry: MachineCatalogEntry::new(
                    "c7g.4xlarge".to_owned(),
                    HostArch::Arm64,
                    16_000,
                    32_768,
                    204_800,
                    None,
                    0,
                    120,
                    1,
                    true,
                    true,
                    580_000,
                ),
                provision_to_attest_ms: LatencyRange::new(15_000, 30_000),
                attest_to_join_ms: LatencyRange::new(2_000, 5_000),
                join_to_active_ms: LatencyRange::new(1_000, 3_000),
                spot_price_bps_of_on_demand: 3_500,
                az_capacity_caps: BTreeMap::new(),
            },
            InstanceClassProfile {
                catalog_entry: MachineCatalogEntry::new(
                    "m7g.4xlarge".to_owned(),
                    HostArch::Arm64,
                    16_000,
                    65_536,
                    204_800,
                    None,
                    0,
                    115,
                    1,
                    true,
                    true,
                    652_000,
                ),
                provision_to_attest_ms: LatencyRange::new(18_000, 35_000),
                attest_to_join_ms: LatencyRange::new(2_000, 5_000),
                join_to_active_ms: LatencyRange::new(1_000, 3_000),
                spot_price_bps_of_on_demand: 3_800,
                az_capacity_caps: BTreeMap::new(),
            },
            InstanceClassProfile {
                catalog_entry: MachineCatalogEntry::new(
                    "c7i.4xlarge".to_owned(),
                    HostArch::X86_64,
                    16_000,
                    32_768,
                    204_800,
                    None,
                    0,
                    125,
                    1,
                    true,
                    true,
                    714_000,
                ),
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

    pub(crate) fn catalog(&self) -> Vec<MachineCatalogEntry> {
        self.classes
            .iter()
            .map(|c| c.catalog_entry.clone())
            .collect()
    }

    pub(crate) fn class_by_name(&self, machine_type: &str) -> Option<&InstanceClassProfile> {
        self.classes
            .iter()
            .find(|c| c.catalog_entry.machine_type() == machine_type)
    }

    pub(crate) fn hourly_cost_micros(
        &self,
        machine_type: &str,
        capacity_type: CapacityType,
    ) -> u64 {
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
