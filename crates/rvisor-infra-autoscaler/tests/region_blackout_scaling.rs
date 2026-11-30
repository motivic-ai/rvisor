#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use rvisor_infra_autoscaler::{
    BurstTierConfig, BurstTierKind, BurstingCloudRouter, BurstingPolicy, CapacityType, Clock,
    CloudError, CloudQuota, FleetCloudDriver, FleetLaunchRequest, MachineCatalogEntry, ManualClock,
    QuotaLimit, RegionBlackoutCloudGuard, RegionBlackoutScaler, RegionScalerTransition,
    RegionScalingPolicy, SimulatedCloudDriver, SpilloverAllocation, SpilloverReason,
    plan_fleet_requests,
};
use rvisor_infra_membership::{RegionState, RegionStatusEvent};
use rvisor_protocol::HostArch;

fn region_event(
    region_id: &str,
    previous_state: Option<RegionState>,
    state: RegionState,
    epoch: u64,
    updated_at_unix_ms: u64,
    reason: &str,
) -> RegionStatusEvent {
    RegionStatusEvent {
        region_id: region_id.to_owned(),
        previous_state,
        state,
        epoch,
        updated_at_unix_ms,
        reason: reason.to_owned(),
    }
}

fn sample_catalog() -> Vec<MachineCatalogEntry> {
    vec![MachineCatalogEntry {
        machine_type: "c7g.4xlarge".to_owned(),
        arch: HostArch::Arm64,
        cpu_millis: 16_000,
        ram_mib: 32_768,
        disk_mib: 100_000,
        gpu_kind: None,
        gpu_count: 0,
        cpu_perf_score: 100,
        numa_nodes: 1,
        supports_spot: true,
        supports_on_demand: true,
        hourly_cost_micros: 500_000,
    }]
}

fn sample_quotas() -> CloudQuota {
    CloudQuota {
        on_demand: QuotaLimit::new(2_000, 200),
        spot: QuotaLimit::new(2_000, 200),
        per_family_on_demand: BTreeMap::new(),
        per_family_spot: BTreeMap::new(),
    }
}

fn sample_request(region: &str, target_count: u32, token: &str) -> FleetLaunchRequest {
    FleetLaunchRequest {
        target_count,
        candidate_machine_types: vec!["c7g.4xlarge".to_owned()],
        capacity_type: CapacityType::Spot,
        region: region.to_owned(),
        idempotency_token: token.to_owned(),
    }
}

#[test]
fn monotonic_epoch_fencing_and_full_lifecycle() {
    let clock = Arc::new(ManualClock::new(10_000));
    let mut scaler = RegionBlackoutScaler::new(RegionScalingPolicy::default(), clock.clone());

    // Initial Healthy -> Degraded (epoch 1)
    let t1 = scaler.apply_event(&region_event(
        "us-west-2",
        Some(RegionState::Healthy),
        RegionState::Degraded,
        1,
        10_000,
        "elevated api latency",
    ));
    assert_eq!(
        t1,
        RegionScalerTransition::Applied {
            region: "us-west-2".into(),
            previous: RegionState::Healthy,
            current: RegionState::Degraded,
            epoch: 1,
        }
    );
    assert!(scaler.is_provisioning_allowed("us-west-2"));

    // Duplicate epoch 1 is ignored idempotently.
    let dup = scaler.apply_event(&region_event(
        "us-west-2",
        Some(RegionState::Healthy),
        RegionState::Blackout,
        1,
        10_100,
        "duplicate epoch",
    ));
    assert_eq!(
        dup,
        RegionScalerTransition::IgnoredStale {
            region: "us-west-2".into(),
            event_epoch: 1,
            current_epoch: 1,
        }
    );
    assert_eq!(scaler.region_state("us-west-2"), RegionState::Degraded);

    // Degraded -> Blackout (epoch 2)
    clock.advance_ms(5_000);
    let t2 = scaler.apply_event(&region_event(
        "us-west-2",
        Some(RegionState::Degraded),
        RegionState::Blackout,
        2,
        15_000,
        "regional control-plane outage",
    ));
    assert_eq!(
        t2,
        RegionScalerTransition::Applied {
            region: "us-west-2".into(),
            previous: RegionState::Degraded,
            current: RegionState::Blackout,
            epoch: 2,
        }
    );
    assert!(!scaler.is_provisioning_allowed("us-west-2"));
    assert_eq!(
        scaler
            .region_entry("us-west-2")
            .unwrap()
            .observed_at_unix_ms,
        15_000
    );

    // Out-of-order stale epoch 1 trying to reset to Healthy is ignored.
    let stale = scaler.apply_event(&region_event(
        "us-west-2",
        None,
        RegionState::Healthy,
        1,
        9_000,
        "late delivery",
    ));
    assert_eq!(
        stale,
        RegionScalerTransition::IgnoredStale {
            region: "us-west-2".into(),
            event_epoch: 1,
            current_epoch: 2,
        }
    );
    assert_eq!(scaler.region_state("us-west-2"), RegionState::Blackout);
    assert!(!scaler.is_provisioning_allowed("us-west-2"));

    // Blackout -> Recovering (epoch 3)
    clock.advance_ms(30_000);
    let t3 = scaler.apply_event(&region_event(
        "us-west-2",
        Some(RegionState::Blackout),
        RegionState::Recovering,
        3,
        45_000,
        "recovery gate passed",
    ));
    assert_eq!(
        t3,
        RegionScalerTransition::Applied {
            region: "us-west-2".into(),
            previous: RegionState::Blackout,
            current: RegionState::Recovering,
            epoch: 3,
        }
    );
    assert!(scaler.is_provisioning_allowed("us-west-2"));

    // Recovering -> Healthy (epoch 4)
    clock.advance_ms(60_000);
    let t4 = scaler.apply_event(&region_event(
        "us-west-2",
        Some(RegionState::Recovering),
        RegionState::Healthy,
        4,
        105_000,
        "steady state restored",
    ));
    assert_eq!(
        t4,
        RegionScalerTransition::Applied {
            region: "us-west-2".into(),
            previous: RegionState::Recovering,
            current: RegionState::Healthy,
            epoch: 4,
        }
    );
    assert!(scaler.is_provisioning_allowed("us-west-2"));

    let stats = scaler.stats();
    assert_eq!(stats.events_applied, 4);
    assert_eq!(stats.stale_events_ignored, 2);
    assert_eq!(stats.blackouts_entered, 1);
    assert_eq!(stats.recoveries_completed, 1);
}

#[test]
fn blackout_suppresses_local_and_spills_with_surge_and_tick_cap() {
    let clock = Arc::new(ManualClock::new(1_000));
    let policy = RegionScalingPolicy {
        blackout_spillover_factor_bps: 12_000, // 1.2x surge pre-warming
        max_spillover_per_tick: 15,
        ..RegionScalingPolicy::default()
    }
    .with_spillover_targets(
        "us-west-2",
        vec!["us-east-1".to_owned(), "eu-west-1".to_owned()],
    );

    let mut scaler = RegionBlackoutScaler::new(policy, clock);
    scaler.apply_event(&region_event(
        "us-west-2",
        Some(RegionState::Healthy),
        RegionState::Blackout,
        1,
        1_000,
        "fiber cut",
    ));

    // Demand: us-west-2 needs 20 -> 1.2x surge = 24 spillover instances.
    // us-east-1 has 5 local demand + up to 15 spillover (capped by max_spillover_per_tick).
    // Remaining 9 spill over into eu-west-1.
    let demand = BTreeMap::from([("us-west-2".to_owned(), 20), ("us-east-1".to_owned(), 5)]);

    let plan = scaler.plan_regional_launches(&demand);
    assert_eq!(plan.launches_by_region.get("us-west-2").copied(), Some(0));
    assert_eq!(plan.launches_by_region.get("us-east-1").copied(), Some(20));
    assert_eq!(plan.launches_by_region.get("eu-west-1").copied(), Some(9));
    assert_eq!(plan.paused_regions, vec!["us-west-2".to_owned()]);
    assert!(plan.unmet_demand.is_empty());
    assert_eq!(
        plan.spillover_routes,
        vec![
            SpilloverAllocation {
                from_region: "us-west-2".to_owned(),
                to_region: "us-east-1".to_owned(),
                instances: 15,
                reason: SpilloverReason::RegionBlackout,
            },
            SpilloverAllocation {
                from_region: "us-west-2".to_owned(),
                to_region: "eu-west-1".to_owned(),
                instances: 9,
                reason: SpilloverReason::RegionBlackout,
            },
        ]
    );
}

#[test]
fn cascading_multi_region_blackout_skips_unhealthy_and_reports_unmet_demand() {
    let clock = Arc::new(ManualClock::new(2_000));
    let policy = RegionScalingPolicy {
        max_spillover_per_tick: 10,
        ..RegionScalingPolicy::default()
    }
    .with_spillover_targets(
        "us-west-2",
        vec!["us-east-1".to_owned(), "eu-west-1".to_owned()],
    );

    let mut scaler = RegionBlackoutScaler::new(policy, clock);
    // Primary region and primary spillover target are both in Blackout.
    scaler.apply_event(&region_event(
        "us-west-2",
        Some(RegionState::Healthy),
        RegionState::Blackout,
        1,
        2_000,
        "west outage",
    ));
    scaler.apply_event(&region_event(
        "us-east-1",
        Some(RegionState::Healthy),
        RegionState::Blackout,
        1,
        2_050,
        "east outage",
    ));

    let demand = BTreeMap::from([("us-west-2".to_owned(), 14)]);
    let plan = scaler.plan_regional_launches(&demand);

    // us-east-1 is skipped because it is also Blackout; eu-west-1 takes 10 (max_spillover_per_tick)
    // and 4 remain unmet.
    assert_eq!(plan.launches_by_region.get("us-west-2").copied(), Some(0));
    assert_eq!(plan.launches_by_region.get("us-east-1").copied(), None);
    assert_eq!(plan.launches_by_region.get("eu-west-1").copied(), Some(10));
    assert_eq!(plan.paused_regions, vec!["us-west-2".to_owned()]);
    assert_eq!(plan.unmet_demand.get("us-west-2").copied(), Some(4));
    assert_eq!(
        plan.spillover_routes,
        vec![SpilloverAllocation {
            from_region: "us-west-2".to_owned(),
            to_region: "eu-west-1".to_owned(),
            instances: 10,
            reason: SpilloverReason::RegionBlackout,
        }]
    );

    // Now eu-west-1 ALSO enters Blackout -> ALL targets blacked out -> 100% unmet demand.
    scaler.apply_event(&region_event(
        "eu-west-1",
        Some(RegionState::Healthy),
        RegionState::Blackout,
        1,
        2_100,
        "eu outage",
    ));
    let total_outage = scaler.plan_regional_launches(&demand);
    assert_eq!(
        total_outage.launches_by_region.get("us-west-2").copied(),
        Some(0)
    );
    assert!(total_outage.spillover_routes.is_empty());
    assert_eq!(
        total_outage.unmet_demand.get("us-west-2").copied(),
        Some(14)
    );
    assert_eq!(total_outage.paused_regions, vec!["us-west-2".to_owned()]);
}

#[test]
fn degraded_and_recovering_fractional_caps_and_healthy_resumption() {
    let clock = Arc::new(ManualClock::new(3_000));
    let policy = RegionScalingPolicy {
        degraded_scale_cap_bps: 5_000,   // 50% local, 50% spillover
        recovering_scale_cap_bps: 2_500, // 25% gradual local ramp-up
        max_spillover_per_tick: 50,
        ..RegionScalingPolicy::default()
    }
    .with_spillover_targets(
        "us-west-2",
        vec!["us-east-1".to_owned(), "eu-west-1".to_owned()],
    );

    let mut scaler = RegionBlackoutScaler::new(policy, clock);
    let demand = BTreeMap::from([("us-west-2".to_owned(), 7)]);

    // 1. Degraded: ceil(7 * 5000 / 10000) = 4 local, remaining 3 spill to healthy us-east-1.
    scaler.apply_event(&region_event(
        "us-west-2",
        Some(RegionState::Healthy),
        RegionState::Degraded,
        1,
        3_000,
        "partial packet loss",
    ));
    let degraded_plan = scaler.plan_regional_launches(&demand);
    assert_eq!(
        degraded_plan.launches_by_region.get("us-west-2").copied(),
        Some(4)
    );
    assert_eq!(
        degraded_plan.launches_by_region.get("us-east-1").copied(),
        Some(3)
    );
    assert!(degraded_plan.paused_regions.is_empty());
    assert!(degraded_plan.unmet_demand.is_empty());
    assert_eq!(
        degraded_plan.spillover_routes,
        vec![SpilloverAllocation {
            from_region: "us-west-2".to_owned(),
            to_region: "us-east-1".to_owned(),
            instances: 3,
            reason: SpilloverReason::RegionDegraded,
        }]
    );

    // If us-east-1 is also Degraded, spillover skips it and uses Healthy eu-west-1.
    scaler.apply_event(&region_event(
        "us-east-1",
        Some(RegionState::Healthy),
        RegionState::Degraded,
        1,
        3_050,
        "east degraded too",
    ));
    let skip_degraded = scaler.plan_regional_launches(&demand);
    assert_eq!(
        skip_degraded.launches_by_region.get("us-west-2").copied(),
        Some(4)
    );
    assert_eq!(
        skip_degraded.launches_by_region.get("us-east-1").copied(),
        None
    );
    assert_eq!(
        skip_degraded.launches_by_region.get("eu-west-1").copied(),
        Some(3)
    );

    // 2. Blackout -> Recovering: ceil(7 * 2500 / 10000) = 2 local, no emergency blackout surge.
    scaler.apply_event(&region_event(
        "us-west-2",
        Some(RegionState::Degraded),
        RegionState::Blackout,
        2,
        3_100,
        "blackout",
    ));
    scaler.apply_event(&region_event(
        "us-west-2",
        Some(RegionState::Blackout),
        RegionState::Recovering,
        3,
        3_200,
        "recovering",
    ));
    let recovering_plan = scaler.plan_regional_launches(&demand);
    assert_eq!(
        recovering_plan.launches_by_region.get("us-west-2").copied(),
        Some(2)
    );
    assert!(recovering_plan.paused_regions.is_empty());
    assert!(recovering_plan.spillover_routes.is_empty());
    assert!(recovering_plan.unmet_demand.is_empty());

    // 3. Recovering -> Healthy: returns to 100% (7 local).
    scaler.apply_event(&region_event(
        "us-west-2",
        Some(RegionState::Recovering),
        RegionState::Healthy,
        4,
        3_300,
        "healthy",
    ));
    let healthy_plan = scaler.plan_regional_launches(&demand);
    assert_eq!(
        healthy_plan.launches_by_region.get("us-west-2").copied(),
        Some(7)
    );
    assert!(healthy_plan.spillover_routes.is_empty());
    assert!(healthy_plan.paused_regions.is_empty());
}

#[test]
fn blackout_cloud_guard_wraps_bursting_router_and_enforces_boundary() {
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(50_000));
    let policy = RegionScalingPolicy::default()
        .with_spillover_targets("us-west-2", vec!["us-east-1".to_owned()]);
    let scaler = Arc::new(RwLock::new(RegionBlackoutScaler::new(
        policy,
        clock.clone(),
    )));

    // Build a BurstingCloudRouter for us-west-2 wrapped in RegionBlackoutCloudGuard.
    let west_spot = SimulatedCloudDriver::new(
        "us-west-2",
        sample_catalog(),
        sample_quotas(),
        clock.clone(),
    );
    let west_router = BurstingCloudRouter::new(
        "us-west-2",
        vec![BurstTierConfig {
            name: "west-spot".to_owned(),
            kind: BurstTierKind::PrimaryCloudSpot,
            allow_sensitive: false,
            unit_cost_cents_per_hr: 50,
            priority: 1,
            driver: Box::new(west_spot),
        }],
        BurstingPolicy::default(),
        clock.clone(),
    );
    let west_guard = RegionBlackoutCloudGuard::new(west_router, Arc::clone(&scaler));

    // Also build a guarded driver for fallback region us-east-1.
    let east_driver = SimulatedCloudDriver::new(
        "us-east-1",
        sample_catalog(),
        sample_quotas(),
        clock.clone(),
    );
    let east_guard = RegionBlackoutCloudGuard::new(east_driver, Arc::clone(&scaler));

    // Healthy: launch 2 instances in us-west-2 succeeds.
    let initial = west_guard
        .launch_fleet(&sample_request("us-west-2", 2, "tok-healthy"))
        .expect("healthy launch should succeed");
    assert_eq!(initial.launched.len(), 2);
    let initial_ids: Vec<String> = initial
        .launched
        .iter()
        .map(|inst| inst.instance_id.clone())
        .collect();

    // Transition us-west-2 into Blackout.
    scaler.write().unwrap().apply_event(&region_event(
        "us-west-2",
        Some(RegionState::Healthy),
        RegionState::Blackout,
        1,
        51_000,
        "region blackout",
    ));

    // launch_fleet in us-west-2 is blocked at the CloudDriver boundary with ProviderUnavailable.
    let blocked = west_guard.launch_fleet(&sample_request("us-west-2", 3, "tok-blackout"));
    assert!(
        matches!(blocked, Err(CloudError::ProviderUnavailable(_))),
        "expected ProviderUnavailable during blackout, got: {blocked:?}"
    );
    assert_eq!(west_guard.blocked_launches(), 1);

    // list_instances, quotas, and terminate_instances MUST still succeed during Blackout.
    let listed = west_guard
        .list_instances()
        .expect("list_instances must remain allowed during blackout");
    assert_eq!(listed.len(), 2);
    let quotas = west_guard
        .quotas()
        .expect("quotas must remain allowed during blackout");
    assert!(quotas.spot.remaining_instances > 0);
    let terminated = west_guard
        .terminate_instances(&initial_ids[..1])
        .expect("terminate_instances must remain allowed during blackout");
    assert_eq!(terminated, vec![initial_ids[0].clone()]);

    // Use plan_fleet_requests to route demand from blacked-out us-west-2 to healthy us-east-1.
    let demand = BTreeMap::from([("us-west-2".to_owned(), 4)]);
    let templates = BTreeMap::from([
        (
            "us-west-2".to_owned(),
            sample_request("us-west-2", 1, "tok-plan-west"),
        ),
        (
            "us-east-1".to_owned(),
            sample_request("us-east-1", 1, "tok-plan-east"),
        ),
    ]);
    let plan = scaler.read().unwrap().plan_regional_launches(&demand);
    let fleet_reqs = plan_fleet_requests(&plan, &templates);
    assert_eq!(fleet_reqs.len(), 1);
    assert_eq!(fleet_reqs[0].0, "us-east-1");
    assert_eq!(fleet_reqs[0].1.target_count, 4);

    let spillover_res = east_guard
        .launch_fleet(&fleet_reqs[0].1)
        .expect("spillover launch in healthy us-east-1 should succeed");
    assert_eq!(spillover_res.launched.len(), 4);

    // Transition us-west-2 to Recovering -> launch_fleet resumes immediately!
    scaler.write().unwrap().apply_event(&region_event(
        "us-west-2",
        Some(RegionState::Blackout),
        RegionState::Recovering,
        2,
        52_000,
        "region recovering",
    ));
    let resumed = west_guard
        .launch_fleet(&sample_request("us-west-2", 1, "tok-recovering"))
        .expect("launch_fleet should resume once Recovering");
    assert_eq!(resumed.launched.len(), 1);

    // Transition us-west-2 to Healthy -> continues working cleanly.
    scaler.write().unwrap().apply_event(&region_event(
        "us-west-2",
        Some(RegionState::Recovering),
        RegionState::Healthy,
        3,
        53_000,
        "region healthy",
    ));
    let healthy_again = west_guard
        .launch_fleet(&sample_request("us-west-2", 2, "tok-healthy-again"))
        .expect("launch_fleet should succeed in Healthy");
    assert_eq!(healthy_again.launched.len(), 2);
}
