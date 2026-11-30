#![forbid(unsafe_code)]

//! Integration tests for #687 Sections 2, 3, and 5:
//! - Explicit lifecycle state machines (`state_machine`)
//! - Generic hyperscaler `CloudDriver`, `SimulatedCloudDriver`, and `BareMetalReservationDriver` (`fleet_cloud`)
//! - Singleton active-passive lease guard, startup reconciliation, twofold demand, quotas-first
//!   launch choice, cordon invariants, and deterministic replay (`fleet_core`).

use std::collections::BTreeMap;
use std::sync::Arc;

use rvisor_infra_autoscaler::fleet_cloud::{
    BareMetalHostSlot, BareMetalReservationDriver, CapacityType, CloudDriver, CloudInstance,
    CloudQuota, FleetLaunchRequest, MachineCatalogEntry, ManualClock, ProviderInstanceState,
    QuotaLimit, SimulatedCloudDriver,
};
use rvisor_infra_autoscaler::fleet_core::{
    AutoscalerCore, AutoscalerCoreConfig, AutoscalerFleetError, DemandBucket, FleetDemandSnapshot,
    LeaseToken, TrackedWorker,
};
use rvisor_infra_autoscaler::state_machine::{
    AttachLifecycleState, DrainReason, JobLifecycleState, NodeBinaryVersion, RegionLifecycleState,
    WorkerLifecycleState,
};
use rvisor_protocol::{HostArch, JobTier};

fn sample_catalog() -> Vec<MachineCatalogEntry> {
    vec![
        MachineCatalogEntry {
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
        MachineCatalogEntry {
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
            hourly_cost_micros: 650_000,
        },
        MachineCatalogEntry {
            machine_type: "g5.2xlarge".to_owned(),
            arch: HostArch::X86_64,
            cpu_millis: 8_000,
            ram_mib: 32_768,
            disk_mib: 450_000,
            gpu_kind: Some("nvidia-a10g".to_owned()),
            gpu_count: 1,
            cpu_perf_score: 100,
            numa_nodes: 1,
            supports_spot: true,
            supports_on_demand: true,
            hourly_cost_micros: 1_212_000,
        },
    ]
}

fn generous_quota() -> CloudQuota {
    CloudQuota {
        on_demand: QuotaLimit::new(256, 32),
        spot: QuotaLimit::new(256, 32),
        per_family_on_demand: BTreeMap::new(),
        per_family_spot: BTreeMap::new(),
    }
}

fn valid_lease(owner: &str, fencing_token: u64, expires_at_unix_ms: u64) -> LeaseToken {
    LeaseToken {
        owner_id: owner.to_owned(),
        region: "us-east-1".to_owned(),
        fencing_token,
        expires_at_unix_ms,
    }
}

#[test]
fn worker_lifecycle_state_machine_exhaustive_valid_and_illegal_transitions() {
    use WorkerLifecycleState::*;

    // Happy path including upgrade and cordon/uncordon.
    let v1 = NodeBinaryVersion::new(1);
    let v2 = v1.next();
    assert_eq!(v1.to_string(), "v1");
    assert_eq!(v2.to_string(), "v2");
    assert!(v2 > v1);

    let s = Provisioning
        .try_transition(Attesting)
        .unwrap()
        .try_transition(Joining)
        .unwrap()
        .try_transition(Active)
        .unwrap();
    assert!(s.accepts_placements());
    assert!(s.allows_autoscaler_termination());
    assert!(!s.is_terminal());

    // Active <-> Upgrading
    let s = s.try_transition(Upgrading { target_version: v2 }).unwrap();
    assert!(!s.accepts_placements());
    assert!(!s.allows_autoscaler_termination());
    let s = s.try_transition(Active).unwrap();

    // Active -> Cordoned -> Active (ops-only cordon invariant)
    let cordoned = s.try_transition(Cordoned).unwrap();
    assert!(!cordoned.accepts_placements());
    assert!(cordoned.is_cordoned());
    assert!(!cordoned.allows_autoscaler_termination());
    assert!(!cordoned.is_terminal());

    // Cordoned CANNOT jump directly to Terminating, Drained, or Terminated.
    assert!(cordoned.try_transition(Terminating).is_err());
    assert!(cordoned.try_transition(Drained).is_err());
    assert!(cordoned.try_transition(Terminated).is_err());

    // Ops can uncordon Cordoned -> Active, or explicitly evacuate Cordoned -> Draining.
    let active = cordoned.try_transition(Active).unwrap();
    let draining = cordoned
        .try_transition(Draining {
            reason: DrainReason::OpsRequested,
            deadline_unix_ms: 50_000,
        })
        .unwrap();

    // Tightening Draining on spot interruption with earlier deadline succeeds; later deadline fails.
    let tighter = draining
        .try_transition(Draining {
            reason: DrainReason::SpotInterruption,
            deadline_unix_ms: 40_000,
        })
        .unwrap();
    assert!(
        tighter
            .try_transition(Draining {
                reason: DrainReason::SpotInterruption,
                deadline_unix_ms: 45_000,
            })
            .is_err()
    );

    // Draining -> Drained -> Terminating -> Terminated
    let term = tighter
        .try_transition(Drained)
        .unwrap()
        .try_transition(Terminating)
        .unwrap()
        .try_transition(Terminated)
        .unwrap();
    assert!(term.is_terminal());
    assert!(!term.allows_autoscaler_termination());

    // Terminal states reject every transition (including to Lost or themselves).
    assert!(Terminated.try_transition(Active).is_err());
    assert!(Terminated.try_transition(Lost).is_err());
    assert!(Terminated.try_transition(Terminated).is_err());
    assert!(Lost.try_transition(Active).is_err());
    assert!(Lost.try_transition(Terminated).is_err());

    // Bootstrap failures can terminate directly; illegal skips are rejected.
    assert!(Provisioning.try_transition(Terminating).is_ok());
    assert!(Attesting.try_transition(Terminating).is_ok());
    assert!(Joining.try_transition(Terminating).is_ok());
    assert!(Provisioning.try_transition(Active).is_err());
    assert!(active.try_transition(Terminating).is_err());
    assert!(active.try_transition(Drained).is_err());

    // Any non-terminal state can transition to Lost on heartbeat/cloud disappearance.
    for non_terminal in [
        Provisioning,
        Attesting,
        Joining,
        Active,
        Upgrading { target_version: v2 },
        Cordoned,
        Draining {
            reason: DrainReason::IdleScaleDown,
            deadline_unix_ms: 10_000,
        },
        Drained,
        Terminating,
    ] {
        assert_eq!(non_terminal.try_transition(Lost).unwrap(), Lost);
    }
}

#[test]
fn job_attach_and_region_lifecycle_state_machines() {
    // JobLifecycleState
    let j = JobLifecycleState::Pending
        .try_transition(JobLifecycleState::Placed)
        .unwrap()
        .try_transition(JobLifecycleState::Running)
        .unwrap()
        .try_transition(JobLifecycleState::Stopping)
        .unwrap()
        .try_transition(JobLifecycleState::Stopped)
        .unwrap()
        .try_transition(JobLifecycleState::Pending)
        .unwrap();
    assert_eq!(j, JobLifecycleState::Pending);
    assert!(
        JobLifecycleState::Pending
            .try_transition(JobLifecycleState::Cancelled)
            .unwrap()
            .is_terminal()
    );
    assert!(
        JobLifecycleState::Running
            .try_transition(JobLifecycleState::RegionBlackout)
            .unwrap()
            .try_transition(JobLifecycleState::Pending)
            .is_ok()
    );
    assert!(
        JobLifecycleState::Running
            .try_transition(JobLifecycleState::Missing)
            .unwrap()
            .try_transition(JobLifecycleState::Exited)
            .unwrap()
            .is_terminal()
    );
    // Illegal job transitions
    assert!(
        JobLifecycleState::Pending
            .try_transition(JobLifecycleState::Running)
            .is_err()
    );
    assert!(
        JobLifecycleState::Stopped
            .try_transition(JobLifecycleState::Running)
            .is_err()
    );
    assert!(
        JobLifecycleState::Exited
            .try_transition(JobLifecycleState::Pending)
            .is_err()
    );
    assert!(
        JobLifecycleState::Cancelled
            .try_transition(JobLifecycleState::Pending)
            .is_err()
    );

    // AttachLifecycleState
    let a = AttachLifecycleState::TicketIssued
        .try_transition(AttachLifecycleState::Connecting)
        .unwrap()
        .try_transition(AttachLifecycleState::Streaming)
        .unwrap()
        .try_transition(AttachLifecycleState::Closing)
        .unwrap()
        .try_transition(AttachLifecycleState::Closed)
        .unwrap();
    assert!(a.is_terminal());
    assert!(
        AttachLifecycleState::TicketIssued
            .try_transition(AttachLifecycleState::Streaming)
            .is_err()
    );
    assert!(
        AttachLifecycleState::Closed
            .try_transition(AttachLifecycleState::Connecting)
            .is_err()
    );

    // RegionLifecycleState
    let r = RegionLifecycleState::Active
        .try_transition(RegionLifecycleState::Degraded)
        .unwrap();
    assert!(r.accepts_new_placements());
    let r = r.try_transition(RegionLifecycleState::Blackout).unwrap();
    assert!(r.is_blackout());
    assert!(!r.accepts_new_placements());
    // Blackout must recover via Recovering, never straight to Active/Degraded.
    assert!(r.try_transition(RegionLifecycleState::Active).is_err());
    assert!(r.try_transition(RegionLifecycleState::Degraded).is_err());
    let r = r
        .try_transition(RegionLifecycleState::Recovering)
        .unwrap()
        .try_transition(RegionLifecycleState::Active)
        .unwrap();
    assert_eq!(r, RegionLifecycleState::Active);
}

#[test]
fn singleton_lease_fencing_and_expiry_block_all_mutations() {
    let clock = Arc::new(ManualClock::new(10_000));
    let driver = SimulatedCloudDriver::new(
        "us-east-1",
        sample_catalog(),
        generous_quota(),
        Arc::clone(&clock) as Arc<dyn rvisor_infra_autoscaler::Clock>,
    );
    let mut core = AutoscalerCore::new(driver, Arc::clone(&clock), AutoscalerCoreConfig::default());

    let demand = FleetDemandSnapshot {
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

    // 1. Expired lease blocks both reconcile_startup and step with zero cloud calls.
    let expired = valid_lease("leader-a", 1, 10_000);
    assert!(matches!(
        core.reconcile_startup(&expired),
        Err(AutoscalerFleetError::LeaseExpired { .. })
    ));
    assert!(matches!(
        core.step(&expired, &demand),
        Err(AutoscalerFleetError::LeaseExpired { .. })
    ));
    assert_eq!(core.driver().launch_calls(), 0);
    assert_eq!(core.driver().terminate_calls(), 0);

    // 2. Wrong region is rejected.
    let wrong_region = LeaseToken {
        owner_id: "leader-a".to_owned(),
        region: "eu-west-1".to_owned(),
        fencing_token: 1,
        expires_at_unix_ms: 50_000,
    };
    assert!(matches!(
        core.step(&wrong_region, &demand),
        Err(AutoscalerFleetError::LeaseRegionMismatch { .. })
    ));
    assert_eq!(core.driver().launch_calls(), 0);

    // 3. Valid leader-a at fencing token 5 succeeds.
    let leader_a = valid_lease("leader-a", 5, 50_000);
    let report = core.step(&leader_a, &demand).unwrap();
    assert_eq!(report.launched.len(), 1);
    assert_eq!(core.driver().launch_calls(), 1);

    // 4. Rolling deploy standby leader-b takes over with fencing token 6.
    let leader_b = valid_lease("leader-b", 6, 90_000);
    let _ = core
        .step(&leader_b, &FleetDemandSnapshot::default())
        .unwrap();

    // 5. Old leader-a (token 5) is now FENCED — cannot launch or terminate!
    let huge_demand = FleetDemandSnapshot {
        passive: vec![],
        pending_waiting: vec![DemandBucket::cpu(
            JobTier::Spot,
            HostArch::Arm64,
            10,
            64_000,
            128_000,
            50_000,
        )],
    };
    let calls_before = core.driver().launch_calls();
    let terms_before = core.driver().terminate_calls();
    let stale_err = core.step(&leader_a, &huge_demand).unwrap_err();
    assert!(matches!(
        stale_err,
        AutoscalerFleetError::LeaseFenced {
            token: 5,
            highest_observed: 6
        }
    ));
    assert!(
        stale_err
            .to_string()
            .contains("stale token 5 < highest observed 6")
    );
    assert_eq!(core.driver().launch_calls(), calls_before);
    assert_eq!(core.driver().terminate_calls(), terms_before);

    // 6. Conflicting owner with the same fencing token 6 is also fenced.
    let impostor = valid_lease("leader-c", 6, 90_000);
    let conflict_err = core.step(&impostor, &huge_demand).unwrap_err();
    assert!(matches!(
        conflict_err,
        AutoscalerFleetError::LeaseFenced {
            token: 6,
            highest_observed: 6
        }
    ));
    assert!(
        conflict_err
            .to_string()
            .contains("conflicting owner for token 6")
    );
    assert_eq!(core.driver().launch_calls(), calls_before);
}

#[test]
fn startup_reconciliation_adopts_orphans_marks_lost_and_preserves_cordoned() {
    let clock = Arc::new(ManualClock::new(20_000));
    let driver = SimulatedCloudDriver::new(
        "us-east-1",
        sample_catalog(),
        generous_quota(),
        Arc::clone(&clock) as Arc<dyn rvisor_infra_autoscaler::Clock>,
    );

    // Cloud currently has:
    // - orphan-running (unknown to autoscaler -> adopted as Joining)
    // - orphan-pending (unknown to autoscaler -> adopted as Provisioning)
    // - w-cordoned (known Cordoned -> preserved untouched)
    // - w-terminating (cloud reports Terminated -> Terminated)
    // - w-missing is NOT in cloud (known Active -> Lost)
    driver.insert_instance(CloudInstance {
        instance_id: "orphan-running".to_owned(),
        machine_type: "c7g.4xlarge".to_owned(),
        capacity_type: CapacityType::OnDemand,
        region: "us-east-1".to_owned(),
        availability_zone: "us-east-1a".to_owned(),
        provider_state: ProviderInstanceState::Running,
        launched_at_unix_ms: 15_000,
        worker_id: Some("wrk-orphan-1".to_owned()),
        labels: BTreeMap::new(),
    });
    driver.insert_instance(CloudInstance {
        instance_id: "orphan-pending".to_owned(),
        machine_type: "c7g.4xlarge".to_owned(),
        capacity_type: CapacityType::Spot,
        region: "us-east-1".to_owned(),
        availability_zone: "us-east-1b".to_owned(),
        provider_state: ProviderInstanceState::Pending,
        launched_at_unix_ms: 19_000,
        worker_id: None,
        labels: BTreeMap::new(),
    });
    driver.insert_instance(CloudInstance {
        instance_id: "w-cordoned".to_owned(),
        machine_type: "c7g.4xlarge".to_owned(),
        capacity_type: CapacityType::OnDemand,
        region: "us-east-1".to_owned(),
        availability_zone: "us-east-1a".to_owned(),
        provider_state: ProviderInstanceState::Running,
        launched_at_unix_ms: 10_000,
        worker_id: Some("wrk-cordoned".to_owned()),
        labels: BTreeMap::new(),
    });
    driver.insert_instance(CloudInstance {
        instance_id: "w-terminating".to_owned(),
        machine_type: "c7g.4xlarge".to_owned(),
        capacity_type: CapacityType::Spot,
        region: "us-east-1".to_owned(),
        availability_zone: "us-east-1a".to_owned(),
        provider_state: ProviderInstanceState::Terminated,
        launched_at_unix_ms: 5_000,
        worker_id: Some("wrk-term".to_owned()),
        labels: BTreeMap::new(),
    });

    let initial_workers = vec![
        TrackedWorker {
            instance_id: "w-cordoned".to_owned(),
            worker_id: Some("wrk-cordoned".to_owned()),
            machine_type: "c7g.4xlarge".to_owned(),
            capacity_type: CapacityType::OnDemand,
            region: "us-east-1".to_owned(),
            availability_zone: "us-east-1a".to_owned(),
            lifecycle: WorkerLifecycleState::Cordoned,
            binary_version: NodeBinaryVersion::new(3),
            launched_at_unix_ms: 10_000,
            idle_since_unix_ms: None,
            active_jobs: 0,
            used_cpu_millis: 0,
            used_ram_mib: 0,
            used_disk_mib: 0,
            used_gpus: 0,
        },
        TrackedWorker {
            instance_id: "w-terminating".to_owned(),
            worker_id: Some("wrk-term".to_owned()),
            machine_type: "c7g.4xlarge".to_owned(),
            capacity_type: CapacityType::Spot,
            region: "us-east-1".to_owned(),
            availability_zone: "us-east-1a".to_owned(),
            lifecycle: WorkerLifecycleState::Terminating,
            binary_version: NodeBinaryVersion::new(3),
            launched_at_unix_ms: 5_000,
            idle_since_unix_ms: None,
            active_jobs: 0,
            used_cpu_millis: 0,
            used_ram_mib: 0,
            used_disk_mib: 0,
            used_gpus: 0,
        },
        TrackedWorker {
            instance_id: "w-missing".to_owned(),
            worker_id: Some("wrk-missing".to_owned()),
            machine_type: "c7g.4xlarge".to_owned(),
            capacity_type: CapacityType::Spot,
            region: "us-east-1".to_owned(),
            availability_zone: "us-east-1b".to_owned(),
            lifecycle: WorkerLifecycleState::Active,
            binary_version: NodeBinaryVersion::new(3),
            launched_at_unix_ms: 5_000,
            idle_since_unix_ms: None,
            active_jobs: 1,
            used_cpu_millis: 2_000,
            used_ram_mib: 4_096,
            used_disk_mib: 1_024,
            used_gpus: 0,
        },
    ];

    let mut core = AutoscalerCore::with_initial_workers(
        driver,
        Arc::clone(&clock),
        AutoscalerCoreConfig::default(),
        initial_workers,
    );

    let lease = valid_lease("leader-1", 1, 100_000);
    let rec = core.reconcile_startup(&lease).unwrap();

    assert_eq!(
        rec.adopted_instances,
        vec!["orphan-pending".to_owned(), "orphan-running".to_owned()]
    );
    assert_eq!(
        rec.transitioned_to_terminated,
        vec!["w-terminating".to_owned()]
    );
    assert_eq!(rec.transitioned_to_lost, vec!["w-missing".to_owned()]);
    assert_eq!(rec.preserved_cordoned, vec!["w-cordoned".to_owned()]);

    assert_eq!(
        core.worker("orphan-running").unwrap().lifecycle,
        WorkerLifecycleState::Joining
    );
    assert_eq!(
        core.worker("orphan-pending").unwrap().lifecycle,
        WorkerLifecycleState::Provisioning
    );
    assert_eq!(
        core.worker("w-cordoned").unwrap().lifecycle,
        WorkerLifecycleState::Cordoned
    );
    assert_eq!(
        core.worker("w-terminating").unwrap().lifecycle,
        WorkerLifecycleState::Terminated
    );
    assert_eq!(
        core.worker("w-missing").unwrap().lifecycle,
        WorkerLifecycleState::Lost
    );

    // Subsequent step with demand that fits inside the adopted orphan-running (16 vCPU OnDemand)
    // must NOT double-launch!
    let demand = FleetDemandSnapshot {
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
    let tick = core.step(&lease, &demand).unwrap();
    assert!(tick.launched.is_empty());
    assert_eq!(core.driver().launch_calls(), 0);
}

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
fn bare_metal_reservation_driver_1_to_1_behavior() {
    let clock = Arc::new(ManualClock::new(5_000));
    let catalog = vec![MachineCatalogEntry {
        machine_type: "bm.arm64.64c".to_owned(),
        arch: HostArch::Arm64,
        cpu_millis: 64_000,
        ram_mib: 262_144,
        disk_mib: 2_048_000,
        gpu_kind: None,
        gpu_count: 0,
        cpu_perf_score: 200,
        numa_nodes: 2,
        supports_spot: false,
        supports_on_demand: true,
        hourly_cost_micros: 0,
    }];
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
fn zero_capacity_catalog_entry_does_not_cause_unbounded_launch_loop() {
    let clock = Arc::new(ManualClock::new(10_000));
    let lease = valid_lease("leader-1", 1, 500_000);

    // Case 1: Only a zero-disk catalog entry exists while disk_mib > 0 is demanded.
    // Must NEVER launch in an unbounded loop; must report a clean shortfall and 0 launches.
    let zero_disk_catalog = vec![MachineCatalogEntry {
        machine_type: "diskless.4xlarge".to_owned(),
        arch: HostArch::Arm64,
        cpu_millis: 16_000,
        ram_mib: 32_768,
        disk_mib: 0,
        gpu_kind: None,
        gpu_count: 0,
        cpu_perf_score: 100,
        numa_nodes: 1,
        supports_spot: true,
        supports_on_demand: true,
        hourly_cost_micros: 100_000,
    }];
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
        MachineCatalogEntry {
            machine_type: "g5.broken".to_owned(),
            arch: HostArch::X86_64,
            cpu_millis: 8_000,
            ram_mib: 32_768,
            disk_mib: 450_000,
            gpu_kind: Some("nvidia-a10g".to_owned()),
            gpu_count: 0,
            cpu_perf_score: 120,
            numa_nodes: 1,
            supports_spot: true,
            supports_on_demand: true,
            hourly_cost_micros: 100_000,
        },
        MachineCatalogEntry {
            machine_type: "g5.2xlarge".to_owned(),
            arch: HostArch::X86_64,
            cpu_millis: 8_000,
            ram_mib: 32_768,
            disk_mib: 450_000,
            gpu_kind: Some("nvidia-a10g".to_owned()),
            gpu_count: 1,
            cpu_perf_score: 100,
            numa_nodes: 1,
            supports_spot: true,
            supports_on_demand: true,
            hourly_cost_micros: 1_212_000,
        },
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
        MachineCatalogEntry {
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
        MachineCatalogEntry {
            machine_type: "c7g.8xlarge".to_owned(),
            arch: HostArch::Arm64,
            cpu_millis: 32_000,
            ram_mib: 65_536,
            disk_mib: 409_600,
            gpu_kind: None,
            gpu_count: 0,
            cpu_perf_score: 120,
            numa_nodes: 1,
            supports_spot: true,
            supports_on_demand: true,
            hourly_cost_micros: 1_160_000,
        },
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

#[test]
fn bare_metal_host_reuse_readopted_by_reconcile_startup_without_double_launch() {
    let clock = Arc::new(ManualClock::new(10_000));
    let catalog = vec![MachineCatalogEntry {
        machine_type: "bm.arm64.64c".to_owned(),
        arch: HostArch::Arm64,
        cpu_millis: 64_000,
        ram_mib: 262_144,
        disk_mib: 2_048_000,
        gpu_kind: None,
        gpu_count: 0,
        cpu_perf_score: 200,
        numa_nodes: 2,
        supports_spot: false,
        supports_on_demand: true,
        hourly_cost_micros: 0,
    }];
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
    let catalog = vec![MachineCatalogEntry {
        machine_type: "bm.arm64.64c".to_owned(),
        arch: HostArch::Arm64,
        cpu_millis: 64_000,
        ram_mib: 262_144,
        disk_mib: 2_048_000,
        gpu_kind: None,
        gpu_count: 0,
        cpu_perf_score: 200,
        numa_nodes: 2,
        supports_spot: false,
        supports_on_demand: true,
        hourly_cost_micros: 0,
    }];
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
