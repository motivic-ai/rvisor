#![forbid(unsafe_code)]

use std::sync::Arc;

use rvisor_infra_log::raft::StateMachine;
use rvisor_infra_membership::{
    EventHub, EventSubscription, MembershipCommand, MembershipEvent, MembershipStateMachine,
    RegionCapacitySnapshot, RegionGpuCapacity, RegionState,
};
use rvisor_infra_scheduler::{
    FallbackAttempt, FallbackDecision, MultiRegionFallbackPlanner, RegionBlackoutCoordinator,
    RegionPeerConfig, RegionPlacementDemand, RegionPreference, RegionSkipReason, ReplicationGroup,
    pack_region_shard_id,
};
use rvisor_protocol::{GpuKind, JobId, JobTier, LeaderTerm};

fn peer(region_id: u16, region_name: &str, allow_sensitive_failover: bool) -> RegionPeerConfig {
    RegionPeerConfig {
        region_id,
        region_name: region_name.to_owned(),
        allow_sensitive_failover,
    }
}

fn capacity_snapshot(
    region_id: &str,
    free_cpu_millis: u64,
    free_memory_mib: u64,
    gpus: Vec<RegionGpuCapacity>,
    allow_sensitive: bool,
) -> RegionCapacitySnapshot {
    RegionCapacitySnapshot {
        region_id: region_id.to_owned(),
        state: RegionState::Healthy,
        epoch: 1,
        healthy_workers: 4,
        total_workers: 4,
        free_cpu_millis,
        free_memory_mib,
        on_demand_workers: 2,
        spot_workers: 2,
        gpus,
        allow_sensitive,
        updated_at_unix_ms: 1_000,
    }
}

fn apply_membership_region_update(
    sm: &mut MembershipStateMachine,
    raft_index: &mut u64,
    region_id: &str,
    state: RegionState,
    expected_epoch: Option<u64>,
    updated_at_unix_ms: u64,
    reason: &str,
) {
    let cmd = MembershipCommand::UpdateRegionStatus {
        region_id: region_id.to_owned(),
        state,
        expected_epoch,
        updated_at_unix_ms,
        reason: reason.to_owned(),
    };
    let encoded = cmd.encode().expect("encode UpdateRegionStatus");
    let idx = *raft_index;
    *raft_index += 1;
    let reply = sm.apply(idx, LeaderTerm(1), &encoded);
    assert!(
        !reply.is_empty() && reply[0] == 0,
        "expected Ok reply from MembershipStateMachine::apply for {region_id} -> {state}"
    );
}

fn drain_membership_event(sub: &EventSubscription) -> MembershipEvent {
    sub.try_recv()
        .expect("expected MembershipEvent in EventHub")
}

fn setup_cluster() -> (
    MembershipStateMachine,
    EventSubscription,
    u64,
    MultiRegionFallbackPlanner,
) {
    let hub = Arc::new(EventHub::new());
    let sub = hub.subscribe();
    let mut sm = MembershipStateMachine::new(Arc::clone(&hub));
    let mut raft_index = 1u64;

    let coord = RegionBlackoutCoordinator::new(vec![
        ReplicationGroup {
            group_id: "na-primary".into(),
            members: vec![
                peer(1, "us-east-1", false),
                peer(2, "us-west-2", false),
                peer(3, "us-central-1", true),
            ],
        },
        ReplicationGroup {
            group_id: "eu-primary".into(),
            members: vec![peer(10, "eu-central-1", true)],
        },
    ])
    .expect("valid replication groups");
    let mut planner = MultiRegionFallbackPlanner::from_coordinator(coord);

    for (idx, region) in ["us-east-1", "us-west-2", "us-central-1", "eu-central-1"]
        .iter()
        .enumerate()
    {
        apply_membership_region_update(
            &mut sm,
            &mut raft_index,
            region,
            RegionState::Healthy,
            Some(0),
            1_000 + idx as u64,
            "initial registration",
        );
        let ev = drain_membership_event(&sub);
        assert!(planner.apply_membership_event(&ev));
    }

    assert!(planner.update_region_capacity(capacity_snapshot(
        "us-east-1",
        32_000,
        65_536,
        vec![RegionGpuCapacity {
            gpu_kind: "NVIDIA H100 80GB HBM3".into(),
            free_gpus: 4,
            total_gpus: 8,
            available_workers: 2,
        }],
        false,
    )));
    assert!(planner.update_region_capacity(capacity_snapshot(
        "us-west-2",
        32_000,
        65_536,
        vec![RegionGpuCapacity {
            gpu_kind: "NVIDIA H100 80GB HBM3".into(),
            free_gpus: 8,
            total_gpus: 8,
            available_workers: 2,
        }],
        false,
    )));
    assert!(planner.update_region_capacity(capacity_snapshot(
        "us-central-1",
        32_000,
        65_536,
        vec![RegionGpuCapacity {
            gpu_kind: "NVIDIA H100 80GB HBM3".into(),
            free_gpus: 4,
            total_gpus: 4,
            available_workers: 1,
        }],
        true,
    )));
    assert!(planner.update_region_capacity(capacity_snapshot(
        "eu-central-1",
        32_000,
        65_536,
        vec![RegionGpuCapacity {
            gpu_kind: "NVIDIA L40S".into(),
            free_gpus: 8,
            total_gpus: 8,
            available_workers: 2,
        }],
        true,
    )));

    (sm, sub, raft_index, planner)
}

#[test]
fn healthy_primary_selects_primary_and_stamps_job_region_id() {
    let (_sm, _sub, _raft_index, mut planner) = setup_cluster();

    let pref = RegionPreference::with_fallback(vec![
        "us-east-1".into(),
        "us-west-2".into(),
        "eu-central-1".into(),
    ])
    .unwrap();
    let req = RegionPlacementDemand::cpu_only(4_000, 8_192, JobTier::OnDemand);

    let decision = planner.select_region(&pref, &req);
    assert_eq!(
        decision,
        FallbackDecision::Selected {
            region_name: "us-east-1".into(),
            region_id: 1,
            is_primary: true,
            fallback_index: 0,
            skipped: Vec::new(),
        }
    );

    let region_id = planner
        .resolve_job_region_id(&decision)
        .expect("resolved primary region_id");
    assert_eq!(region_id, 1);

    let shard = pack_region_shard_id(region_id, 7).expect("valid packed shard");
    let job_id = JobId::new(shard, 42);
    assert_eq!(job_id.region_id(), 1);
    assert_eq!(job_id.local_shard(), 7);
}

#[test]
fn degraded_and_blackout_membership_transitions_drive_automatic_fallback() {
    let (mut sm, sub, mut raft_index, mut planner) = setup_cluster();

    let pref = RegionPreference::with_fallback(vec![
        "us-east-1".into(),
        "us-west-2".into(),
        "eu-central-1".into(),
    ])
    .unwrap();
    let req = RegionPlacementDemand::cpu_only(2_000, 4_096, JobTier::OnDemand);

    // Transition us-east-1 -> Degraded via MembershipStateMachine.
    apply_membership_region_update(
        &mut sm,
        &mut raft_index,
        "us-east-1",
        RegionState::Degraded,
        Some(1),
        2_000,
        "elevated packet loss",
    );
    let degraded_event = drain_membership_event(&sub);
    assert!(planner.apply_membership_event(&degraded_event));

    let decision_degraded = planner.select_region(&pref, &req);
    assert_eq!(
        decision_degraded,
        FallbackDecision::Selected {
            region_name: "us-west-2".into(),
            region_id: 2,
            is_primary: false,
            fallback_index: 1,
            skipped: vec![FallbackAttempt {
                region_name: "us-east-1".into(),
                region_id: Some(1),
                reason: RegionSkipReason::RegionDegraded,
            }],
        }
    );
    let shard = pack_region_shard_id(
        planner.resolve_job_region_id(&decision_degraded).unwrap(),
        3,
    )
    .unwrap();
    assert_eq!(JobId::new(shard, 100).region_id(), 2);

    // Escalate us-east-1 -> Blackout and apply via RegionStatusRecord snapshot.
    apply_membership_region_update(
        &mut sm,
        &mut raft_index,
        "us-east-1",
        RegionState::Blackout,
        Some(2),
        3_000,
        "regional power loss",
    );
    let _ = drain_membership_event(&sub);
    let record = sm
        .get_region_status("us-east-1")
        .expect("status record in membership")
        .clone();
    assert!(planner.apply_region_status(&record));

    let decision_blackout = planner.select_region(&pref, &req);
    assert_eq!(
        decision_blackout,
        FallbackDecision::Selected {
            region_name: "us-west-2".into(),
            region_id: 2,
            is_primary: false,
            fallback_index: 1,
            skipped: vec![FallbackAttempt {
                region_name: "us-east-1".into(),
                region_id: Some(1),
                reason: RegionSkipReason::RegionBlackout,
            }],
        }
    );
    let shard = pack_region_shard_id(
        planner.resolve_job_region_id(&decision_blackout).unwrap(),
        5,
    )
    .unwrap();
    assert_eq!(JobId::new(shard, 101).region_id(), 2);
}

#[test]
fn operator_cordon_and_uncordon_fail_over_and_return_to_primary() {
    let (_sm, _sub, _raft_index, mut planner) = setup_cluster();

    let pref =
        RegionPreference::with_fallback(vec!["us-east-1".into(), "us-west-2".into()]).unwrap();
    let req = RegionPlacementDemand::cpu_only(2_000, 4_096, JobTier::OnDemand);

    assert!(planner.cordon_region("us-east-1"));
    assert!(planner.is_region_cordoned("us-east-1"));

    let cordoned = planner.select_region(&pref, &req);
    assert_eq!(
        cordoned,
        FallbackDecision::Selected {
            region_name: "us-west-2".into(),
            region_id: 2,
            is_primary: false,
            fallback_index: 1,
            skipped: vec![FallbackAttempt {
                region_name: "us-east-1".into(),
                region_id: Some(1),
                reason: RegionSkipReason::RegionCordoned,
            }],
        }
    );

    assert!(planner.uncordon_region("us-east-1"));
    assert!(!planner.is_region_cordoned("us-east-1"));

    let restored = planner.select_region(&pref, &req);
    assert_eq!(
        restored,
        FallbackDecision::Selected {
            region_name: "us-east-1".into(),
            region_id: 1,
            is_primary: true,
            fallback_index: 0,
            skipped: Vec::new(),
        }
    );
}

#[test]
fn gpu_class_exhaustion_in_primary_falls_back_to_secondary_with_matching_gpus() {
    let (_sm, _sub, _raft_index, mut planner) = setup_cluster();

    // Primary has only L40S free (0 H100 free); secondary has 8 free H100s.
    assert!(planner.update_region_capacity(capacity_snapshot(
        "us-east-1",
        32_000,
        65_536,
        vec![RegionGpuCapacity {
            gpu_kind: "NVIDIA L40S".into(),
            free_gpus: 4,
            total_gpus: 4,
            available_workers: 2,
        }],
        false,
    )));

    let pref =
        RegionPreference::with_fallback(vec!["us-east-1".into(), "us-west-2".into()]).unwrap();
    let req = RegionPlacementDemand::cpu_only(8_000, 16_384, JobTier::OnDemand)
        .with_gpu(4, GpuKind::new("H100").unwrap());

    let decision = planner.select_region(&pref, &req);
    assert_eq!(
        decision,
        FallbackDecision::Selected {
            region_name: "us-west-2".into(),
            region_id: 2,
            is_primary: false,
            fallback_index: 1,
            skipped: vec![FallbackAttempt {
                region_name: "us-east-1".into(),
                region_id: Some(1),
                reason: RegionSkipReason::NoMatchingGpuClass,
            }],
        }
    );
}

#[test]
fn cpu_and_memory_exhaustion_in_primary_falls_back_to_secondary() {
    let (_sm, _sub, _raft_index, mut planner) = setup_cluster();

    // Primary is nearly full (only 500m CPU / 512 MiB RAM free).
    assert!(planner.update_region_capacity(capacity_snapshot(
        "us-east-1",
        500,
        512,
        Vec::new(),
        false,
    )));

    let pref =
        RegionPreference::with_fallback(vec!["us-east-1".into(), "us-west-2".into()]).unwrap();
    let req = RegionPlacementDemand::cpu_only(4_000, 8_192, JobTier::OnDemand);

    let decision = planner.select_region(&pref, &req);
    assert_eq!(
        decision,
        FallbackDecision::Selected {
            region_name: "us-west-2".into(),
            region_id: 2,
            is_primary: false,
            fallback_index: 1,
            skipped: vec![FallbackAttempt {
                region_name: "us-east-1".into(),
                region_id: Some(1),
                reason: RegionSkipReason::InsufficientCapacity,
            }],
        }
    );
}

#[test]
fn pinned_region_returns_exhausted_on_blackout_without_failing_over() {
    let (mut sm, sub, mut raft_index, mut planner) = setup_cluster();

    apply_membership_region_update(
        &mut sm,
        &mut raft_index,
        "us-east-1",
        RegionState::Blackout,
        Some(1),
        2_000,
        "blackout",
    );
    let ev = drain_membership_event(&sub);
    assert!(planner.apply_membership_event(&ev));

    // Even if multiple regions are listed, allow_fallback = false stops after index 0.
    let pref =
        RegionPreference::new(vec!["us-east-1".into(), "us-west-2".into()], false, false).unwrap();
    let req = RegionPlacementDemand::cpu_only(2_000, 4_096, JobTier::OnDemand);

    let decision = planner.select_region(&pref, &req);
    assert_eq!(
        decision,
        FallbackDecision::Exhausted {
            skipped: vec![FallbackAttempt {
                region_name: "us-east-1".into(),
                region_id: Some(1),
                reason: RegionSkipReason::RegionBlackout,
            }],
        }
    );
    assert_eq!(planner.resolve_job_region_id(&decision), None);
    assert_eq!(planner.stats().exhausted_placements, 1);
}

#[test]
fn expand_replication_group_discovers_healthy_peers_automatically() {
    let (mut sm, sub, mut raft_index, mut planner) = setup_cluster();

    apply_membership_region_update(
        &mut sm,
        &mut raft_index,
        "us-east-1",
        RegionState::Blackout,
        Some(1),
        2_000,
        "blackout",
    );
    let ev = drain_membership_event(&sub);
    assert!(planner.apply_membership_event(&ev));

    // Single primary region with expand_replication_group = true discovers us-west-2 (id=2)
    // and us-central-1 (id=3) in ascending region_id order.
    let pref = RegionPreference::with_replication_group_fallback("us-east-1").unwrap();
    let req = RegionPlacementDemand::cpu_only(2_000, 4_096, JobTier::Spot);

    let decision = planner.select_region(&pref, &req);
    assert_eq!(
        decision,
        FallbackDecision::Selected {
            region_name: "us-west-2".into(),
            region_id: 2,
            is_primary: false,
            fallback_index: 1,
            skipped: vec![FallbackAttempt {
                region_name: "us-east-1".into(),
                region_id: Some(1),
                reason: RegionSkipReason::RegionBlackout,
            }],
        }
    );
}

#[test]
fn sensitive_workload_skips_non_sensitive_regions_and_selects_sensitive_peer() {
    let (_sm, _sub, _raft_index, mut planner) = setup_cluster();

    // us-east-1 (allow_sensitive = false) and us-west-2 (allow_sensitive = false) must both
    // be skipped with SensitiveNotPermitted; us-central-1 (allow_sensitive = true) wins.
    let pref = RegionPreference::with_replication_group_fallback("us-east-1").unwrap();
    let req = RegionPlacementDemand::cpu_only(4_000, 8_192, JobTier::OnDemand).with_sensitive(true);

    let decision = planner.select_region(&pref, &req);
    assert_eq!(
        decision,
        FallbackDecision::Selected {
            region_name: "us-central-1".into(),
            region_id: 3,
            is_primary: false,
            fallback_index: 2,
            skipped: vec![
                FallbackAttempt {
                    region_name: "us-east-1".into(),
                    region_id: Some(1),
                    reason: RegionSkipReason::SensitiveNotPermitted,
                },
                FallbackAttempt {
                    region_name: "us-west-2".into(),
                    region_id: Some(2),
                    reason: RegionSkipReason::SensitiveNotPermitted,
                },
            ],
        }
    );

    let shard = pack_region_shard_id(planner.resolve_job_region_id(&decision).unwrap(), 1).unwrap();
    assert_eq!(JobId::new(shard, 777).region_id(), 3);
}
