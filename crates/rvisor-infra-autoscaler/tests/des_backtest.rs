#![forbid(unsafe_code)]

//! Integration tests for the deterministic Discrete-Event Simulation (DES) backtester
//! (`rvisor-infra-autoscaler::des`, #687 Section 7).

use rvisor_infra_autoscaler::{
    AutoscalerCoreConfig, CapacityType, DesSimulator, SimCloudProfile, TraceEvent,
    WorkloadScenario, compare_policies,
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
