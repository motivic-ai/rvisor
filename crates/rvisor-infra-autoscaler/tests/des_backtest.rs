#![forbid(unsafe_code)]

//! Integration tests for the deterministic Discrete-Event Simulation (DES) backtester
//! (`rvisor-infra-autoscaler::des`, #687 Section 7).

use rvisor_infra_autoscaler::{
    AutoscalerCoreConfig, CapacityType, DesSimulator, LatencyRange, QuotaLimit, SimCloudProfile,
    TraceEvent, WorkerLifecycleState, WorkloadScenario, compare_policies,
};
use rvisor_protocol::JobTier;

#[test]
fn replay_determinism_bit_for_bit_identical() {
    let config = AutoscalerCoreConfig::default();

    for seed in [42u64, 1337u64] {
        let scenarios = [
            WorkloadScenario::diurnal_traffic(seed),
            WorkloadScenario::burst_10x_spike(seed),
            WorkloadScenario::spot_reclaim_storm(seed),
            WorkloadScenario::az_stockout_fallback(seed),
        ];

        for scenario in &scenarios {
            let run_a = DesSimulator::run_scenario(scenario, config.clone(), seed);
            let run_b = DesSimulator::run_scenario(scenario, config.clone(), seed);

            assert_eq!(
                run_a, run_b,
                "scorecard mismatch on repeated replay for {}",
                scenario.name
            );
            assert_eq!(
                run_a.state_digest, run_b.state_digest,
                "state_digest mismatch on repeated replay for {}",
                scenario.name
            );
            assert_eq!(
                run_a.total_instance_hours.to_bits(),
                run_b.total_instance_hours.to_bits(),
                "total_instance_hours bits mismatch for {}",
                scenario.name
            );
        }
    }

    // Distinct seeds must produce distinct decision fingerprints.
    let s1 = WorkloadScenario::burst_10x_spike(1);
    let s2 = WorkloadScenario::burst_10x_spike(2);
    let r1 = DesSimulator::run_scenario(&s1, config.clone(), 1);
    let r2 = DesSimulator::run_scenario(&s2, config, 2);
    assert_ne!(r1.state_digest, r2.state_digest);
}

#[test]
fn scenario_diurnal_traffic_scales_smoothly_without_thrashing() {
    let scenario = WorkloadScenario::diurnal_traffic(2026);
    let config = AutoscalerCoreConfig {
        headroom_bps: 2_500,
        idle_scale_down_cooldown_ms: 300_000,
        idle_drain_timeout_ms: 60_000,
        max_scale_down_per_tick: 4,
        min_active_workers: 2,
        allow_spot_to_on_demand_fallback: false,
    };

    let card = DesSimulator::run_scenario(&scenario, config, 2026);
    assert_eq!(card.simulated_duration_ms, 24 * 3_600_000);
    assert!(
        card.total_jobs >= 2_500,
        "expected >= 2500 jobs in 24h diurnal trace, got {}",
        card.total_jobs
    );
    assert_eq!(
        card.rejected_or_timed_out_jobs, 0,
        "diurnal traffic should have zero job timeouts"
    );
    assert_eq!(card.admitted_jobs, card.total_jobs);
    assert!(
        card.scale_up_actions > 0,
        "diurnal peak should trigger scale-up"
    );
    assert!(
        card.scale_down_actions > 0,
        "diurnal trough should trigger scale-down"
    );
    assert!(
        card.scale_down_actions <= card.scale_up_actions + 4,
        "scale-down should not thrash excessively (up={}, down={})",
        card.scale_up_actions,
        card.scale_down_actions
    );
    assert!(card.total_instance_hours > 0.0);
    assert!(card.total_cost_millicents > 0);
    assert!(
        card.mean_cpu_utilization_bps > 1_000 && card.mean_cpu_utilization_bps <= 10_000,
        "utilization out of expected band: {} bps",
        card.mean_cpu_utilization_bps
    );
    assert!(card.peak_workers >= 4);
}

#[test]
fn scenario_burst_10x_spike_absorbs_surge_with_bounded_wait() {
    let scenario = WorkloadScenario::burst_10x_spike(77);
    let config = AutoscalerCoreConfig {
        headroom_bps: 2_500,
        idle_scale_down_cooldown_ms: 180_000,
        idle_drain_timeout_ms: 60_000,
        max_scale_down_per_tick: 4,
        min_active_workers: 2,
        allow_spot_to_on_demand_fallback: false,
    };

    let card = DesSimulator::run_scenario(&scenario, config, 77);
    assert_eq!(card.rejected_or_timed_out_jobs, 0);
    assert_eq!(card.admitted_jobs, card.total_jobs);
    assert!(
        card.scale_up_actions >= 4,
        "10x burst should trigger substantial scale-up, got {}",
        card.scale_up_actions
    );
    assert!(
        card.scale_down_actions > 0,
        "post-burst quiet period should scale back down"
    );
    assert!(
        card.queued_jobs_p99_wait_ms <= 90_000,
        "p99 wait during 10x burst should remain bounded, got {}ms",
        card.queued_jobs_p99_wait_ms
    );
}

#[test]
fn scenario_spot_reclaim_storm_preserves_on_demand_sla() {
    let scenario = WorkloadScenario::spot_reclaim_storm(99);
    let config = AutoscalerCoreConfig {
        headroom_bps: 2_000,
        idle_scale_down_cooldown_ms: 300_000,
        idle_drain_timeout_ms: 60_000,
        max_scale_down_per_tick: 4,
        min_active_workers: 2,
        allow_spot_to_on_demand_fallback: false,
    };

    let mut sim = DesSimulator::new(scenario.profile.clone(), config, 99);
    let card = sim.run(&scenario.events, scenario.horizon_ms);

    assert!(
        card.spot_reclaims >= 4,
        "expected >= 4 reclaimed spot workers across two 40% waves, got {}",
        card.spot_reclaims
    );
    assert!(
        card.scale_up_actions > 0,
        "autoscaler must launch replacement workers after spot reclaim storm"
    );
    assert_eq!(
        card.on_demand_slo_breaches, 0,
        "spot reclaim storm must cause ZERO on-demand SLO breaches"
    );
    assert_eq!(card.rejected_or_timed_out_jobs, 0);
    assert!(
        sim.tracked_workers()
            .values()
            .any(|w| w.capacity_type == CapacityType::OnDemand),
        "on-demand workers must exist to isolate on-demand jobs"
    );
}

#[test]
fn scenario_az_stockout_fallback_uses_secondary_class() {
    let scenario = WorkloadScenario::az_stockout_fallback(555);
    let config = AutoscalerCoreConfig {
        headroom_bps: 3_000,
        idle_scale_down_cooldown_ms: 600_000,
        idle_drain_timeout_ms: 60_000,
        max_scale_down_per_tick: 4,
        min_active_workers: 2,
        allow_spot_to_on_demand_fallback: false,
    };

    let mut sim = DesSimulator::new(scenario.profile.clone(), config, 555);
    let card = sim.run(&scenario.events, scenario.horizon_ms);

    assert!(
        card.stockout_events > 0,
        "primary class stockout window should record stockout events"
    );
    assert!(
        card.fallback_class_launches > 0,
        "autoscaler must fall back to secondary class (m7g.4xlarge) during stockout"
    );
    assert!(
        sim.tracked_workers()
            .values()
            .any(|w| w.machine_type == "m7g.4xlarge"),
        "expected tracked worker of secondary class m7g.4xlarge"
    );
    assert_eq!(card.rejected_or_timed_out_jobs, 0);
    assert_eq!(card.admitted_jobs, card.total_jobs);
    assert!(
        card.queued_jobs_p99_wait_ms <= 90_000,
        "p99 wait during stockout fallback should remain bounded, got {}ms",
        card.queued_jobs_p99_wait_ms
    );
    assert!(
        card.on_demand_slo_breaches <= 5,
        "on-demand SLO breaches during stockout ramp should stay tiny, got {}",
        card.on_demand_slo_breaches
    );
}

#[test]
fn on_demand_never_placed_on_reclaimable_workers() {
    let mut profile = SimCloudProfile::default_production();
    profile.initial_on_demand_workers = 0;
    profile.initial_spot_workers = 4;
    profile.autoscaler_tick_interval_ms = 5_000;

    let trace = vec![
        TraceEvent::job_arrival(1_000, JobTier::OnDemand, 2_000, 4_096, 60_000, true),
        TraceEvent::job_arrival(2_000, JobTier::OnDemand, 2_000, 4_096, 60_000, true),
    ];

    let mut sim = DesSimulator::new(profile, AutoscalerCoreConfig::default(), 123);
    let card = sim.run(&trace, 180_000);

    assert_eq!(card.admitted_jobs, 2);
    assert_eq!(card.rejected_or_timed_out_jobs, 0);
    // Because no OnDemand workers existed initially, the autoscaler had to scale up OnDemand
    // capacity rather than placing OnDemand jobs on the 4 idle Spot workers.
    assert!(
        card.scale_up_actions >= 1,
        "expected OnDemand scale-up instead of placing on Spot"
    );
    assert!(
        card.queued_jobs_p99_wait_ms >= 15_000,
        "OnDemand jobs must wait for OnDemand provisioning rather than landing on idle Spot"
    );
    assert!(
        sim.tracked_workers()
            .values()
            .any(|w| w.capacity_type == CapacityType::OnDemand)
    );
}

#[test]
fn region_blackout_pauses_and_recovers_cleanly() {
    let mut profile = SimCloudProfile::default_production();
    profile.autoscaler_tick_interval_ms = 10_000;
    profile.default_job_timeout_ms = 300_000;

    let trace = vec![
        TraceEvent::job_arrival(5_000, JobTier::Spot, 2_000, 4_096, 60_000, false),
        TraceEvent::region_blackout(20_000, "us-east-1", 40_000),
        TraceEvent::job_arrival(30_000, JobTier::Spot, 2_000, 4_096, 60_000, false),
        TraceEvent::job_arrival(70_000, JobTier::OnDemand, 2_000, 4_096, 60_000, true),
    ];

    let mut sim_a = DesSimulator::new(profile.clone(), AutoscalerCoreConfig::default(), 88);
    let card_a = sim_a.run(&trace, 240_000);

    let mut sim_b = DesSimulator::new(profile, AutoscalerCoreConfig::default(), 88);
    let card_b = sim_b.run(&trace, 240_000);

    assert_eq!(card_a, card_b);
    assert_eq!(card_a.admitted_jobs, 3);
    assert_eq!(card_a.rejected_or_timed_out_jobs, 0);
}

#[test]
fn compare_policies_demonstrates_cost_vs_latency_tradeoff() {
    let scenario = WorkloadScenario::burst_10x_spike(31415);

    // Aggressive warm-headroom policy: higher headroom, slower scale-down, larger warm floor.
    let aggressive_headroom = AutoscalerCoreConfig {
        headroom_bps: 5_000,
        idle_scale_down_cooldown_ms: 900_000,
        idle_drain_timeout_ms: 60_000,
        max_scale_down_per_tick: 2,
        min_active_workers: 6,
        allow_spot_to_on_demand_fallback: false,
    };

    // Lean / cost-focused policy: tight headroom, fast scale-down, minimal warm floor.
    let conservative_lean = AutoscalerCoreConfig {
        headroom_bps: 500,
        idle_scale_down_cooldown_ms: 60_000,
        idle_drain_timeout_ms: 30_000,
        max_scale_down_per_tick: 6,
        min_active_workers: 0,
        allow_spot_to_on_demand_fallback: false,
    };

    let cmp = compare_policies(
        &scenario.profile,
        &scenario.events,
        scenario.horizon_ms,
        31415,
        aggressive_headroom.clone(),
        conservative_lean.clone(),
    );

    // Candidate (lean) should cost less and achieve higher CPU utilization than aggressive headroom.
    assert!(
        cmp.cost_delta_pct < 0.0 && cmp.cost_delta_bps < 0,
        "expected lean policy to reduce cost vs aggressive headroom: baseline={} candidate={} delta={:.2}%",
        cmp.baseline.total_cost_millicents,
        cmp.candidate.total_cost_millicents,
        cmp.cost_delta_pct
    );
    assert!(
        cmp.utilization_delta_bps > 0,
        "expected lean policy to have higher CPU utilization: baseline={}bps candidate={}bps",
        cmp.baseline.mean_cpu_utilization_bps,
        cmp.candidate.mean_cpu_utilization_bps
    );
    // Aggressive headroom should have equal or lower p99 admission wait during the 10x spike.
    assert!(
        cmp.p99_wait_delta_ms >= 0,
        "expected lean policy p99 wait ({}ms) >= aggressive headroom ({}ms)",
        cmp.candidate.queued_jobs_p99_wait_ms,
        cmp.baseline.queued_jobs_p99_wait_ms
    );

    // Policy comparison itself must be 100% deterministic.
    let cmp_repeat = compare_policies(
        &scenario.profile,
        &scenario.events,
        scenario.horizon_ms,
        31415,
        aggressive_headroom,
        conservative_lean,
    );
    assert_eq!(cmp, cmp_repeat);
}

#[test]
fn evacuated_spot_job_ignores_stale_first_job_complete() {
    let mut profile = SimCloudProfile::default_production();
    profile.initial_on_demand_workers = 0;
    profile.initial_spot_workers = 1;
    profile.autoscaler_tick_interval_ms = 5_000;
    // Keep a single deterministic 16-vCPU class with exact 7s total provisioning latency
    // (5s provision->attest + 1s attest->join + 1s join->active).
    profile.classes.truncate(1);
    profile.classes[0].provision_to_attest_ms = LatencyRange::new(5_000, 5_000);
    profile.classes[0].attest_to_join_ms = LatencyRange::new(1_000, 1_000);
    profile.classes[0].join_to_active_ms = LatencyRange::new(1_000, 1_000);
    // Allow at most 2 concurrent spot instances (the initial draining worker + 1 replacement),
    // so Job 2 arriving at t=101s must wait on the replacement worker until Job 1 completes.
    profile.initial_quotas.spot = QuotaLimit::new(32, 2);

    let config = AutoscalerCoreConfig {
        headroom_bps: 0,
        idle_scale_down_cooldown_ms: 600_000,
        idle_drain_timeout_ms: 60_000,
        max_scale_down_per_tick: 1,
        min_active_workers: 0,
        allow_spot_to_on_demand_fallback: false,
    };

    // Timeline:
    // - t=0s:     Job 1 (16 vCPU, 100s) starts on initial spot worker; stale JobComplete(attempt=1) at t=100s.
    // - t=20s:    100% spot reclaim wave evacuates Job 1 to Pending with remaining_duration=80s,
    //             then the t=20s autoscaler tick launches 1 replacement spot worker.
    // - t=27s:    Replacement spot worker becomes Active; Job 1 re-placed (attempt=2), completes at t=107s.
    // - t=100s:   Stale JobComplete(attempt=1) fires and MUST be ignored.
    // - t=107s:   Real JobComplete(attempt=2) fires and completes Job 1.
    let base_trace = vec![
        TraceEvent::job_arrival(0, JobTier::Spot, 16_000, 16_384, 100_000, false),
        TraceEvent::spot_reclaim_wave(20_000, 10_000, 120_000, None),
    ];

    // Phase A: stop at t=105s (after stale t=100s event, before real t=107s completion).
    // Job 1 must STILL be running on the replacement active worker.
    let mut sim_mid = DesSimulator::new(profile.clone(), config.clone(), 42);
    let card_mid = sim_mid.run(&base_trace, 105_000);
    assert_eq!(card_mid.spot_reclaims, 1);
    assert_eq!(card_mid.admitted_jobs, 1);
    assert!(
        sim_mid
            .tracked_workers()
            .values()
            .any(|w| w.lifecycle == WorkerLifecycleState::Active
                && w.active_jobs == 1
                && w.used_cpu_millis == 16_000),
        "evacuated spot job was completed prematurely by stale first JobComplete event"
    );

    // Phase B: enqueue Job 2 at t=101s (full 16 vCPU) and run past both completions to t=150s.
    // Because Job 1 finishes its remaining 80s at t=107s (27s + 80s), Job 2 must wait exactly 6s
    // (107s - 101s), proving neither premature completion at t=100s nor full 100s duration reset.
    let mut full_trace = base_trace;
    full_trace.push(TraceEvent::job_arrival(
        101_000,
        JobTier::Spot,
        16_000,
        16_384,
        20_000,
        false,
    ));
    let mut sim_full = DesSimulator::new(profile, config, 42);
    let card_full = sim_full.run(&full_trace, 150_000);
    assert_eq!(card_full.admitted_jobs, 2);
    assert_eq!(card_full.rejected_or_timed_out_jobs, 0);
    assert_eq!(
        card_full.queued_jobs_p99_wait_ms, 6_000,
        "expected Job 2 to wait 6000ms until Job 1's remaining 80s completes at t=107s, got {}ms",
        card_full.queued_jobs_p99_wait_ms
    );
    assert!(
        sim_full
            .tracked_workers()
            .values()
            .all(|w| w.active_jobs == 0),
        "all jobs should have completed cleanly by t=150s"
    );
}

#[test]
fn empty_availability_zones_does_not_panic() {
    let mut profile = SimCloudProfile::default_production();
    profile.availability_zones.clear();
    profile.initial_on_demand_workers = 2;
    profile.initial_spot_workers = 2;
    profile.autoscaler_tick_interval_ms = 5_000;
    profile.default_job_timeout_ms = 30_000;

    let trace = vec![
        TraceEvent::job_arrival(1_000, JobTier::OnDemand, 2_000, 4_096, 60_000, true),
        TraceEvent::job_arrival(2_000, JobTier::Spot, 2_000, 4_096, 60_000, false),
    ];

    let mut sim = DesSimulator::new(profile, AutoscalerCoreConfig::default(), 7);
    let card = sim.run(&trace, 60_000);

    assert_eq!(card.peak_workers, 0);
    assert_eq!(card.scale_up_actions, 0);
    assert_eq!(card.admitted_jobs, 0);
    assert_eq!(card.rejected_or_timed_out_jobs, 2);
    assert!(sim.tracked_workers().is_empty());
}
