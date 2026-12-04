use rvisor_infra_autoscaler::fleet_cloud::{
    CapacityType, CloudQuota, MachineCatalogEntry, ManualClock, QuotaLimit, SimulatedCloudDriver,
};
use rvisor_infra_autoscaler::fleet_core::{
    AutoscalerCore, AutoscalerCoreConfig, DemandBucket, FleetDemandSnapshot, TrackedWorker,
};
use rvisor_infra_autoscaler::state_machine::{
    DrainReason, NodeBinaryVersion, WorkerLifecycleState,
};
use rvisor_protocol::{HostArch, JobTier};
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::harness::{generous_quota, sample_catalog, valid_lease};

#[test]
fn quotas_first_then_demand_type_and_spot_ice_fallback() {
    let clock = Arc::new(ManualClock::new(1_000));

    // Case 1: OnDemand demand NEVER launches Spot even when OnDemand quota is 0 and Spot quota is huge.
    let zero_od_quota = CloudQuota {
        on_demand: QuotaLimit::new(0, 0),
        spot: QuotaLimit::new(512, 32),
        per_family_on_demand: BTreeMap::new(),
        per_family_spot: BTreeMap::new(),
    };
    let driver = SimulatedCloudDriver::new(
        "us-east-1",
        sample_catalog(),
        zero_od_quota,
        Arc::clone(&clock) as Arc<dyn rvisor_infra_autoscaler::Clock>,
    );
    let mut core = AutoscalerCore::new(driver, Arc::clone(&clock), AutoscalerCoreConfig::default());
    let lease = valid_lease("leader-1", 1, 100_000);

    let od_demand = FleetDemandSnapshot {
        passive: vec![],
        pending_waiting: vec![DemandBucket::cpu(
            JobTier::OnDemand,
            HostArch::Arm64,
            1,
            8_000,
            16_384,
            10_240,
        )],
    };
    let report = core.step(&lease, &od_demand).unwrap();
    assert!(
        report.launched.is_empty(),
        "OnDemand must never launch Spot"
    );
    assert_eq!(report.quota_capped_shortfalls.len(), 1);
    assert!(!report.quota_capped_shortfalls[0].demand_reclaimable);

    // Case 2: Spot & Batch demand prefers Spot when Spot quota exists, strictly capped by quota.
    let tight_spot_quota = CloudQuota {
        on_demand: QuotaLimit::new(64, 4),
        spot: QuotaLimit::new(32, 2), // allows at most 2x 16-vCPU instances
        per_family_on_demand: BTreeMap::new(),
        per_family_spot: BTreeMap::new(),
    };
    let driver2 = SimulatedCloudDriver::new(
        "us-east-1",
        sample_catalog(),
        tight_spot_quota,
        Arc::clone(&clock) as Arc<dyn rvisor_infra_autoscaler::Clock>,
    );
    let mut core2 = AutoscalerCore::new(
        driver2,
        Arc::clone(&clock),
        AutoscalerCoreConfig {
            allow_spot_to_on_demand_fallback: false,
            ..AutoscalerCoreConfig::default()
        },
    );

    // Demand wants 3x 16-vCPU instances (48_000m CPU), but Spot quota only allows 2.
    let spot_batch_demand = FleetDemandSnapshot {
        passive: vec![],
        pending_waiting: vec![
            DemandBucket::cpu(JobTier::Spot, HostArch::Arm64, 2, 32_000, 32_768, 10_240),
            DemandBucket::cpu(JobTier::Batch, HostArch::Arm64, 1, 16_000, 16_384, 10_240),
        ],
    };
    let report2 = core2.step(&lease, &spot_batch_demand).unwrap();
    assert_eq!(report2.launched.len(), 2);
    assert!(
        report2
            .launched
            .iter()
            .all(|i| i.capacity_type == CapacityType::Spot)
    );
    assert_eq!(report2.quota_capped_shortfalls.len(), 1);
    assert_eq!(report2.quota_capped_shortfalls[0].launched_instances, 2);

    // Case 3: Spot capacity shortage (ICE) on primary candidate falls through to secondary candidate
    // (m7g.4xlarge) in CreateFleet instant mode.
    let driver3 = SimulatedCloudDriver::new(
        "us-east-1",
        sample_catalog(),
        generous_quota(),
        Arc::clone(&clock) as Arc<dyn rvisor_infra_autoscaler::Clock>,
    );
    driver3.set_capacity_cap("c7g.4xlarge", CapacityType::Spot, 0);
    let mut core3 =
        AutoscalerCore::new(driver3, Arc::clone(&clock), AutoscalerCoreConfig::default());
    let spot_demand = FleetDemandSnapshot {
        passive: vec![],
        pending_waiting: vec![DemandBucket::cpu(
            JobTier::Spot,
            HostArch::Arm64,
            1,
            8_000,
            16_384,
            10_240,
        )],
    };
    let report3 = core3.step(&lease, &spot_demand).unwrap();
    assert_eq!(report3.launched.len(), 1);
    assert_eq!(report3.launched[0].machine_type, "m7g.4xlarge");
    assert_eq!(report3.launched[0].capacity_type, CapacityType::Spot);
    assert_eq!(report3.insufficient_capacity.len(), 1);
    assert_eq!(report3.insufficient_capacity[0].machine_type, "c7g.4xlarge");
}

#[test]
fn cordoned_worker_is_never_auto_terminated_while_idle_active_worker_drains_and_terminates() {
    let clock = Arc::new(ManualClock::new(10_000));
    let driver = SimulatedCloudDriver::new(
        "us-east-1",
        sample_catalog(),
        generous_quota(),
        Arc::clone(&clock) as Arc<dyn rvisor_infra_autoscaler::Clock>,
    );
    let config = AutoscalerCoreConfig {
        idle_scale_down_cooldown_ms: 60_000,
        idle_drain_timeout_ms: 30_000,
        min_active_workers: 0,
        ..AutoscalerCoreConfig::default()
    };
    let mut core = AutoscalerCore::new(driver, Arc::clone(&clock), config);
    let lease = valid_lease("leader-1", 1, 500_000);

    // Launch two OnDemand workers.
    let demand = FleetDemandSnapshot {
        passive: vec![],
        pending_waiting: vec![DemandBucket::cpu(
            JobTier::OnDemand,
            HostArch::Arm64,
            2,
            32_000,
            32_768,
            10_240,
        )],
    };
    let r = core.step(&lease, &demand).unwrap();
    assert_eq!(r.launched.len(), 2);
    let id_cordoned = r.launched[0].instance_id.clone();
    let id_idle = r.launched[1].instance_id.clone();

    // Bring both workers to Active.
    for id in [&id_cordoned, &id_idle] {
        core.transition_worker(id, WorkerLifecycleState::Attesting)
            .unwrap();
        core.transition_worker(id, WorkerLifecycleState::Joining)
            .unwrap();
        core.transition_worker(id, WorkerLifecycleState::Active)
            .unwrap();
        core.update_worker_load(id, 0, 0, 0, 0, 0).unwrap();
    }

    // Ops cordons id_cordoned.
    core.cordon_worker(&id_cordoned).unwrap();
    assert_eq!(
        core.worker(&id_cordoned).unwrap().lifecycle,
        WorkerLifecycleState::Cordoned
    );

    // Advance past idle cooldown with zero demand.
    clock.advance_ms(120_000);

    // Tick 1: id_idle enters Draining(IdleScaleDown); id_cordoned is untouched!
    let t1 = core.step(&lease, &FleetDemandSnapshot::default()).unwrap();
    assert_eq!(t1.drains_started.len(), 1);
    assert_eq!(t1.drains_started[0].instance_id, id_idle);
    assert_eq!(t1.drains_started[0].reason, DrainReason::IdleScaleDown);
    assert_eq!(
        core.worker(&id_cordoned).unwrap().lifecycle,
        WorkerLifecycleState::Cordoned
    );

    // Tick 2: id_idle (0 jobs) moves Draining -> Drained -> Terminating.
    clock.advance_ms(5_000);
    let t2 = core.step(&lease, &FleetDemandSnapshot::default()).unwrap();
    assert_eq!(t2.drained_workers, vec![id_idle.clone()]);
    assert_eq!(t2.terminations_requested, vec![id_idle.clone()]);
    assert_eq!(
        core.worker(&id_idle).unwrap().lifecycle,
        WorkerLifecycleState::Terminating
    );
    assert_eq!(
        core.worker(&id_cordoned).unwrap().lifecycle,
        WorkerLifecycleState::Cordoned
    );

    // Tick 3: cloud confirms termination -> Terminated; id_cordoned STILL Cordoned!
    clock.advance_ms(5_000);
    let t3 = core.step(&lease, &FleetDemandSnapshot::default()).unwrap();
    assert_eq!(t3.terminations_confirmed, vec![id_idle.clone()]);
    assert_eq!(
        core.worker(&id_idle).unwrap().lifecycle,
        WorkerLifecycleState::Terminated
    );
    assert_eq!(
        core.worker(&id_cordoned).unwrap().lifecycle,
        WorkerLifecycleState::Cordoned
    );
    assert_eq!(core.driver().terminate_calls(), 1);
}

#[test]
fn spot_interruption_notice_transitions_active_to_draining_and_terminates_after_evacuation() {
    let clock = Arc::new(ManualClock::new(100_000));
    let driver = SimulatedCloudDriver::new(
        "us-east-1",
        sample_catalog(),
        generous_quota(),
        Arc::clone(&clock) as Arc<dyn rvisor_infra_autoscaler::Clock>,
    );
    let mut core = AutoscalerCore::new(driver, Arc::clone(&clock), AutoscalerCoreConfig::default());
    let lease = valid_lease("leader-1", 1, 900_000);

    let demand = FleetDemandSnapshot {
        passive: vec![],
        pending_waiting: vec![DemandBucket::cpu(
            JobTier::Spot,
            HostArch::Arm64,
            1,
            8_000,
            16_384,
            10_240,
        )],
    };
    let r = core.step(&lease, &demand).unwrap();
    let spot_id = r.launched[0].instance_id.clone();

    core.transition_worker(&spot_id, WorkerLifecycleState::Attesting)
        .unwrap();
    core.transition_worker(&spot_id, WorkerLifecycleState::Joining)
        .unwrap();
    core.transition_worker(&spot_id, WorkerLifecycleState::Active)
        .unwrap();
    core.update_worker_load(&spot_id, 2, 8_000, 16_384, 10_240, 0)
        .unwrap();

    // Spot interruption notice arrives with 120s deadline.
    let deadline = clock.now() + 120_000;
    let state = core
        .on_spot_interruption_notice(&spot_id, deadline)
        .unwrap();
    assert_eq!(
        state,
        WorkerLifecycleState::Draining {
            reason: DrainReason::SpotInterruption,
            deadline_unix_ms: deadline,
        }
    );

    // While 2 jobs are still running before deadline, worker remains Draining.
    clock.advance_ms(30_000);
    let t1 = core.step(&lease, &FleetDemandSnapshot::default()).unwrap();
    assert!(t1.drained_workers.is_empty());
    assert!(matches!(
        core.worker(&spot_id).unwrap().lifecycle,
        WorkerLifecycleState::Draining {
            reason: DrainReason::SpotInterruption,
            ..
        }
    ));

    // Jobs finish evacuating -> next tick drains and requests termination.
    core.update_worker_load(&spot_id, 0, 0, 0, 0, 0).unwrap();
    clock.advance_ms(5_000);
    let t2 = core.step(&lease, &FleetDemandSnapshot::default()).unwrap();
    assert_eq!(t2.drained_workers, vec![spot_id.clone()]);
    assert_eq!(t2.terminations_requested, vec![spot_id.clone()]);
    assert_eq!(
        core.worker(&spot_id).unwrap().lifecycle,
        WorkerLifecycleState::Terminating
    );
}

#[test]
fn zero_capacity_catalog_entry_does_not_cause_unbounded_launch_loop() {
    let clock = Arc::new(ManualClock::new(10_000));
    let lease = valid_lease("leader-1", 1, 500_000);

    // Case 1: Only a zero-disk catalog entry exists while disk_mib > 0 is demanded.
    // Must NEVER launch in an unbounded loop; must report a clean shortfall and 0 launches.
    let zero_disk_catalog = vec![MachineCatalogEntry::new(
        "diskless.4xlarge".to_owned(),
        HostArch::Arm64,
        16_000,
        32_768,
        0,
        None,
        0,
        100,
        1,
        true,
        true,
        100_000,
    )];
    let driver = SimulatedCloudDriver::new(
        "us-east-1",
        zero_disk_catalog,
        generous_quota(),
        Arc::clone(&clock) as Arc<dyn rvisor_infra_autoscaler::Clock>,
    );
    let mut core = AutoscalerCore::new(driver, Arc::clone(&clock), AutoscalerCoreConfig::default());
    let disk_demand = FleetDemandSnapshot {
        passive: vec![],
        pending_waiting: vec![DemandBucket::cpu(
            JobTier::OnDemand,
            HostArch::Arm64,
            1,
            4_000,
            8_192,
            10_240,
        )],
    };

    for _ in 0..3 {
        let report = core.step(&lease, &disk_demand).unwrap();
        assert!(
            report.launched.is_empty(),
            "zero-disk catalog entry must never be launched for disk demand"
        );
        assert_eq!(report.quota_capped_shortfalls.len(), 1);
        assert_eq!(report.quota_capped_shortfalls[0].launched_instances, 0);
    }
    assert_eq!(core.driver().launch_calls(), 0);

    // Case 2: Cheaper catalog entry has gpu_count == 0 (misconfigured) while a pricier entry has
    // gpu_count == 1. Must skip the zero-GPU entry and launch the valid GPU entry exactly once.
    let mixed_gpu_catalog = vec![
        MachineCatalogEntry::new(
            "g5.broken".to_owned(),
            HostArch::X86_64,
            8_000,
            32_768,
            450_000,
            Some("nvidia-a10g".to_owned()),
            0,
            120,
            1,
            true,
            true,
            100_000,
        ),
        MachineCatalogEntry::new(
            "g5.2xlarge".to_owned(),
            HostArch::X86_64,
            8_000,
            32_768,
            450_000,
            Some("nvidia-a10g".to_owned()),
            1,
            100,
            1,
            true,
            true,
            1_212_000,
        ),
    ];
    let driver2 = SimulatedCloudDriver::new(
        "us-east-1",
        mixed_gpu_catalog,
        generous_quota(),
        Arc::clone(&clock) as Arc<dyn rvisor_infra_autoscaler::Clock>,
    );
    let mut core2 =
        AutoscalerCore::new(driver2, Arc::clone(&clock), AutoscalerCoreConfig::default());
    let gpu_demand = FleetDemandSnapshot {
        passive: vec![],
        pending_waiting: vec![DemandBucket::gpu(
            JobTier::OnDemand,
            HostArch::X86_64,
            "nvidia-a10g",
            1,
            4_000,
            16_384,
            50_000,
            1,
        )],
    };

    let r1 = core2.step(&lease, &gpu_demand).unwrap();
    assert_eq!(r1.launched.len(), 1);
    assert_eq!(r1.launched[0].machine_type, "g5.2xlarge");
    assert!(r1.quota_capped_shortfalls.is_empty());

    // Second tick must not launch anything further.
    let r2 = core2.step(&lease, &gpu_demand).unwrap();
    assert!(r2.launched.is_empty());
    assert_eq!(core2.driver().launch_calls(), 1);
}

#[test]
fn phase_5b_spot_to_on_demand_fallback_credits_non_reclaimable_capacity() {
    let clock = Arc::new(ManualClock::new(100_000));
    let catalog = vec![
        MachineCatalogEntry::new(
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
        MachineCatalogEntry::new(
            "c7g.8xlarge".to_owned(),
            HostArch::Arm64,
            32_000,
            65_536,
            409_600,
            None,
            0,
            120,
            1,
            true,
            true,
            1_160_000,
        ),
    ];
    // Spot quota is 0 so Phase 5b must fall back to OnDemand.
    let quota = CloudQuota {
        on_demand: QuotaLimit::new(256, 16),
        spot: QuotaLimit::new(0, 0),
        per_family_on_demand: BTreeMap::new(),
        per_family_spot: BTreeMap::new(),
    };
    let driver = SimulatedCloudDriver::new(
        "us-east-1",
        catalog,
        quota,
        Arc::clone(&clock) as Arc<dyn rvisor_infra_autoscaler::Clock>,
    );
    // Force OnDemand fallback in Phase 5b to launch the larger c7g.8xlarge (32 vCPU).
    driver.set_capacity_cap("c7g.4xlarge", CapacityType::OnDemand, 0);

    let existing_idle_od = TrackedWorker {
        instance_id: "w-od-small".to_owned(),
        worker_id: Some("wrk-od-small".to_owned()),
        machine_type: "c7g.4xlarge".to_owned(),
        capacity_type: CapacityType::OnDemand,
        region: "us-east-1".to_owned(),
        availability_zone: "us-east-1a".to_owned(),
        lifecycle: WorkerLifecycleState::Active,
        binary_version: NodeBinaryVersion::new(1),
        launched_at_unix_ms: 10_000,
        idle_since_unix_ms: Some(10_000),
        active_jobs: 0,
        used_cpu_millis: 0,
        used_ram_mib: 0,
        used_disk_mib: 0,
        used_gpus: 0,
    };

    let config = AutoscalerCoreConfig {
        headroom_bps: 0,
        idle_scale_down_cooldown_ms: 30_000,
        idle_drain_timeout_ms: 60_000,
        max_scale_down_per_tick: 2,
        min_active_workers: 0,
        allow_spot_to_on_demand_fallback: true,
    };
    let mut core = AutoscalerCore::with_initial_workers(
        driver,
        Arc::clone(&clock),
        config,
        vec![existing_idle_od],
    );
    let lease = valid_lease("leader-1", 1, 500_000);

    // 16 vCPU OnDemand demand (covered by w-od-small in Phase 5a) + 16 vCPU Spot demand
    // (triggers Phase 5b Spot->OnDemand fallback, launching 1x c7g.8xlarge OnDemand = 32 vCPU).
    // Because the launched c7g.8xlarge is OnDemand, it must credit `cap_non_reclaimable` (48 vCPU
    // total OnDemand). Phase 6 then sees that scaling down idle `w-od-small` (16 vCPU) still leaves
    // 32 vCPU OnDemand >= 16 vCPU OnDemand + 16 vCPU Spot, so `w-od-small` is drained cleanly.
    let demand = FleetDemandSnapshot {
        passive: vec![],
        pending_waiting: vec![
            DemandBucket::cpu(
                JobTier::OnDemand,
                HostArch::Arm64,
                1,
                16_000,
                32_768,
                10_240,
            ),
            DemandBucket::cpu(JobTier::Spot, HostArch::Arm64, 1, 16_000, 32_768, 10_240),
        ],
    };

    let report = core.step(&lease, &demand).unwrap();
    assert_eq!(report.launched.len(), 1);
    assert_eq!(report.launched[0].machine_type, "c7g.8xlarge");
    assert_eq!(report.launched[0].capacity_type, CapacityType::OnDemand);
    assert_eq!(
        report.drains_started.len(),
        1,
        "Phase 6 must see OnDemand fallback credited to cap_non_reclaimable and drain idle w-od-small"
    );
    assert_eq!(report.drains_started[0].instance_id, "w-od-small");
    assert_eq!(report.drains_started[0].reason, DrainReason::IdleScaleDown);
}
