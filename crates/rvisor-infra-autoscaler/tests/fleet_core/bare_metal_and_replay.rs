use rvisor_infra_autoscaler::fleet_cloud::{
    BareMetalHostSlot, BareMetalReservationDriver, CapacityType, CloudDriver, FleetLaunchRequest,
    MachineCatalogEntry, ManualClock, SimulatedCloudDriver,
};
use rvisor_infra_autoscaler::fleet_core::{
    AutoscalerCore, AutoscalerCoreConfig, DemandBucket, FleetDemandSnapshot, LeaseToken,
    TrackedWorker,
};
use rvisor_infra_autoscaler::state_machine::WorkerLifecycleState;
use rvisor_protocol::{HostArch, JobTier};
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::harness::{generous_quota, sample_catalog, valid_lease};

#[test]
fn bare_metal_reservation_driver_1_to_1_behavior() {
    let clock = Arc::new(ManualClock::new(5_000));
    let catalog = vec![MachineCatalogEntry::new(
        "bm.arm64.64c".to_owned(),
        HostArch::Arm64,
        64_000,
        262_144,
        2_048_000,
        None,
        0,
        200,
        2,
        false,
        true,
        0,
    )];
    let inventory = vec![
        BareMetalHostSlot {
            host_id: "bm-rack1-01".to_owned(),
            machine_type: "bm.arm64.64c".to_owned(),
            availability_zone: "dc1-rack1".to_owned(),
            ssh_endpoint: "10.10.1.11:22".to_owned(),
            labels: BTreeMap::new(),
        },
        BareMetalHostSlot {
            host_id: "bm-rack1-02".to_owned(),
            machine_type: "bm.arm64.64c".to_owned(),
            availability_zone: "dc1-rack1".to_owned(),
            ssh_endpoint: "10.10.1.12:22".to_owned(),
            labels: BTreeMap::new(),
        },
    ];
    let driver = BareMetalReservationDriver::new(
        "dc1",
        catalog,
        inventory,
        Arc::clone(&clock) as Arc<dyn rvisor_infra_autoscaler::Clock>,
    );

    assert_eq!(driver.total_slots(), 2);
    assert_eq!(driver.available_slots(), 2);
    assert_eq!(driver.quotas().unwrap().on_demand.remaining_instances, 2);
    assert_eq!(driver.quotas().unwrap().spot.remaining_instances, 0);

    // Spot launch on bare metal returns 0 launched + ICE.
    let spot_res = driver
        .launch_fleet(&FleetLaunchRequest {
            target_count: 1,
            candidate_machine_types: vec!["bm.arm64.64c".to_owned()],
            capacity_type: CapacityType::Spot,
            region: "dc1".to_owned(),
            idempotency_token: "bm-spot-1".to_owned(),
        })
        .unwrap();
    assert!(spot_res.launched.is_empty());
    assert_eq!(spot_res.insufficient_capacity.len(), 1);

    // Claiming 3 slots only claims the 2 fixed hosts (all ReservedBareMetal).
    let claim_res = driver
        .launch_fleet(&FleetLaunchRequest {
            target_count: 3,
            candidate_machine_types: vec!["bm.arm64.64c".to_owned()],
            capacity_type: CapacityType::ReservedBareMetal,
            region: "dc1".to_owned(),
            idempotency_token: "bm-claim-1".to_owned(),
        })
        .unwrap();
    assert_eq!(claim_res.launched.len(), 2);
    assert_eq!(
        claim_res.insufficient_capacity.len(),
        1,
        "partial fulfillment should record InsufficientCapacityError"
    );
    assert!(
        claim_res
            .launched
            .iter()
            .all(|i| i.capacity_type == CapacityType::ReservedBareMetal)
    );
    assert_eq!(driver.available_slots(), 0);
    assert_eq!(driver.list_instances().unwrap().len(), 2);

    // Releasing one slot makes it available again without destroying the fixed host.
    let released = driver
        .terminate_instances(&["bm-rack1-01".to_owned()])
        .unwrap();
    assert_eq!(released, vec!["bm-rack1-01".to_owned()]);
    assert_eq!(driver.available_slots(), 1);
    assert_eq!(driver.quotas().unwrap().on_demand.remaining_instances, 1);
}

#[test]
fn deterministic_replay_produces_bit_identical_reports() {
    fn run_scenario() -> (
        Vec<rvisor_infra_autoscaler::AutoscalerTickReport>,
        BTreeMap<String, TrackedWorker>,
    ) {
        let clock = Arc::new(ManualClock::new(1_000_000));
        let driver = SimulatedCloudDriver::new(
            "us-east-1",
            sample_catalog(),
            generous_quota(),
            Arc::clone(&clock) as Arc<dyn rvisor_infra_autoscaler::Clock>,
        );
        let config = AutoscalerCoreConfig {
            headroom_bps: 2_000,
            idle_scale_down_cooldown_ms: 60_000,
            idle_drain_timeout_ms: 30_000,
            max_scale_down_per_tick: 2,
            min_active_workers: 0,
            allow_spot_to_on_demand_fallback: true,
        };
        let mut core = AutoscalerCore::new(driver, Arc::clone(&clock), config);
        let lease = valid_lease("leader-replay", 42, 5_000_000);

        let mut reports = Vec::new();

        // Tick 1: burst of OnDemand + Spot + GPU demand.
        let d1 = FleetDemandSnapshot {
            passive: vec![],
            pending_waiting: vec![
                DemandBucket::cpu(
                    JobTier::OnDemand,
                    HostArch::Arm64,
                    2,
                    16_000,
                    16_384,
                    10_000,
                ),
                DemandBucket::cpu(JobTier::Spot, HostArch::Arm64, 3, 24_000, 32_768, 20_000),
                DemandBucket::gpu(
                    JobTier::Spot,
                    HostArch::X86_64,
                    "nvidia-a10g",
                    1,
                    4_000,
                    16_384,
                    50_000,
                    1,
                ),
            ],
        };
        reports.push(core.step(&lease, &d1).unwrap());

        // Advance all launched workers to Active.
        let ids: Vec<String> = core.workers().keys().cloned().collect();
        for id in &ids {
            core.transition_worker(id, WorkerLifecycleState::Attesting)
                .unwrap();
            core.transition_worker(id, WorkerLifecycleState::Joining)
                .unwrap();
            core.transition_worker(id, WorkerLifecycleState::Active)
                .unwrap();
            core.update_worker_load(id, 0, 0, 0, 0, 0).unwrap();
        }

        // Tick 2: spot interruption on the last worker, demand drops to 0.
        clock.advance_ms(70_000);
        if let Some(last_id) = ids.last() {
            let _ = core.on_spot_interruption_notice(last_id, clock.now() + 120_000);
        }
        reports.push(core.step(&lease, &FleetDemandSnapshot::default()).unwrap());

        // Tick 3 & 4: drain completion and termination confirmation.
        clock.advance_ms(10_000);
        reports.push(core.step(&lease, &FleetDemandSnapshot::default()).unwrap());
        clock.advance_ms(10_000);
        reports.push(core.step(&lease, &FleetDemandSnapshot::default()).unwrap());

        (reports, core.workers().clone())
    }

    let (reports_a, workers_a) = run_scenario();
    let (reports_b, workers_b) = run_scenario();
    assert_eq!(reports_a, reports_b);
    assert_eq!(workers_a, workers_b);
    assert!(!reports_a[0].launched.is_empty());
}

#[test]
fn bare_metal_host_reuse_readopted_by_reconcile_startup_without_double_launch() {
    let clock = Arc::new(ManualClock::new(10_000));
    let catalog = vec![MachineCatalogEntry::new(
        "bm.arm64.64c".to_owned(),
        HostArch::Arm64,
        64_000,
        262_144,
        2_048_000,
        None,
        0,
        200,
        2,
        false,
        true,
        0,
    )];
    let inventory = vec![BareMetalHostSlot {
        host_id: "bm-rack1-01".to_owned(),
        machine_type: "bm.arm64.64c".to_owned(),
        availability_zone: "dc1-rack1".to_owned(),
        ssh_endpoint: "10.10.1.11:22".to_owned(),
        labels: BTreeMap::new(),
    }];
    let driver = BareMetalReservationDriver::new(
        "dc1",
        catalog,
        inventory,
        Arc::clone(&clock) as Arc<dyn rvisor_infra_autoscaler::Clock>,
    );
    let config = AutoscalerCoreConfig {
        idle_scale_down_cooldown_ms: 30_000,
        idle_drain_timeout_ms: 10_000,
        min_active_workers: 0,
        ..AutoscalerCoreConfig::default()
    };
    let mut core = AutoscalerCore::new(driver, Arc::clone(&clock), config);
    let lease = LeaseToken {
        owner_id: "leader-dc1".to_owned(),
        region: "dc1".to_owned(),
        fencing_token: 1,
        expires_at_unix_ms: 1_000_000,
    };
    let demand = FleetDemandSnapshot {
        passive: vec![],
        pending_waiting: vec![DemandBucket::cpu(
            JobTier::OnDemand,
            HostArch::Arm64,
            1,
            16_000,
            32_768,
            10_240,
        )],
    };

    // 1. Claim bm-rack1-01, bring it Active, then let idle scale-down release it -> Terminated.
    let r1 = core.step(&lease, &demand).unwrap();
    assert_eq!(r1.launched.len(), 1);
    assert_eq!(r1.launched[0].instance_id, "bm-rack1-01");

    core.transition_worker("bm-rack1-01", WorkerLifecycleState::Attesting)
        .unwrap();
    core.transition_worker("bm-rack1-01", WorkerLifecycleState::Joining)
        .unwrap();
    core.transition_worker("bm-rack1-01", WorkerLifecycleState::Active)
        .unwrap();
    core.update_worker_load("bm-rack1-01", 0, 0, 0, 0, 0)
        .unwrap();

    clock.advance_ms(60_000);
    let d1 = core.step(&lease, &FleetDemandSnapshot::default()).unwrap();
    assert_eq!(d1.drains_started.len(), 1);
    clock.advance_ms(5_000);
    let d2 = core.step(&lease, &FleetDemandSnapshot::default()).unwrap();
    assert_eq!(d2.terminations_requested, vec!["bm-rack1-01".to_owned()]);
    clock.advance_ms(5_000);
    let d3 = core.step(&lease, &FleetDemandSnapshot::default()).unwrap();
    assert_eq!(d3.terminations_confirmed, vec!["bm-rack1-01".to_owned()]);
    assert_eq!(
        core.worker("bm-rack1-01").unwrap().lifecycle,
        WorkerLifecycleState::Terminated
    );
    assert_eq!(core.driver().available_slots(), 1);

    // 2. Host bm-rack1-01 is re-claimed in the bare-metal driver while local state still holds
    // the previous Terminated record.
    clock.advance_ms(10_000);
    let reclaimed_at = clock.now();
    let reclaim = core
        .driver()
        .launch_fleet(&FleetLaunchRequest {
            target_count: 1,
            candidate_machine_types: vec!["bm.arm64.64c".to_owned()],
            capacity_type: CapacityType::ReservedBareMetal,
            region: "dc1".to_owned(),
            idempotency_token: "external-reclaim-1".to_owned(),
        })
        .unwrap();
    assert_eq!(reclaim.launched.len(), 1);
    assert_eq!(reclaim.launched[0].instance_id, "bm-rack1-01");

    // 3. reconcile_startup must re-adopt the reused bare-metal host into Joining and refresh its
    // metadata/timestamps.
    let rec = core.reconcile_startup(&lease).unwrap();
    assert_eq!(rec.adopted_instances, vec!["bm-rack1-01".to_owned()]);
    let worker = core.worker("bm-rack1-01").unwrap();
    assert_eq!(worker.lifecycle, WorkerLifecycleState::Joining);
    assert_eq!(worker.launched_at_unix_ms, reclaimed_at);

    // 4. Subsequent step with demand fitting on bm-rack1-01 must NOT double-launch.
    let after = core.step(&lease, &demand).unwrap();
    assert!(after.launched.is_empty());
    assert!(after.quota_capped_shortfalls.is_empty());
}

#[test]
fn bare_metal_reservation_driver_deduplicates_host_ids() {
    let clock = Arc::new(ManualClock::new(5_000));
    let catalog = vec![MachineCatalogEntry::new(
        "bm.arm64.64c".to_owned(),
        HostArch::Arm64,
        64_000,
        262_144,
        2_048_000,
        None,
        0,
        200,
        2,
        false,
        true,
        0,
    )];
    let inventory = vec![
        BareMetalHostSlot {
            host_id: "bm-dup-01".to_owned(),
            machine_type: "bm.arm64.64c".to_owned(),
            availability_zone: "dc1-rack1".to_owned(),
            ssh_endpoint: "10.10.1.11:22".to_owned(),
            labels: BTreeMap::new(),
        },
        BareMetalHostSlot {
            host_id: "bm-dup-01".to_owned(),
            machine_type: "bm.arm64.64c".to_owned(),
            availability_zone: "dc1-rack2".to_owned(),
            ssh_endpoint: "10.10.1.99:22".to_owned(),
            labels: BTreeMap::new(),
        },
        BareMetalHostSlot {
            host_id: "bm-dup-02".to_owned(),
            machine_type: "bm.arm64.64c".to_owned(),
            availability_zone: "dc1-rack1".to_owned(),
            ssh_endpoint: "10.10.1.12:22".to_owned(),
            labels: BTreeMap::new(),
        },
    ];
    let driver = BareMetalReservationDriver::new(
        "dc1",
        catalog,
        inventory,
        Arc::clone(&clock) as Arc<dyn rvisor_infra_autoscaler::Clock>,
    );

    assert_eq!(driver.total_slots(), 2);
    assert_eq!(driver.available_slots(), 2);
    let quota = driver.quotas().unwrap();
    assert_eq!(quota.on_demand.remaining_instances, 2);
    assert_eq!(quota.on_demand.remaining_vcpus, 128);
}
