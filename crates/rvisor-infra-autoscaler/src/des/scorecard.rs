//! DES scorecard and A/B policy comparison types.

use super::engine::DesSimulator;
use super::scenario::{SimCloudProfile, TraceEvent};
use crate::fleet_core::AutoscalerCoreConfig;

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
