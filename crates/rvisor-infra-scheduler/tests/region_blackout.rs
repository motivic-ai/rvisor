#![forbid(unsafe_code)]

use std::sync::Arc;

use rvisor_infra_log::raft::StateMachine;
use rvisor_infra_membership::{
    EventHub, MembershipCommand, MembershipEvent, MembershipStateMachine, RegionState,
    RegionStatusEvent,
};
use rvisor_infra_scheduler::{
    BlackoutAction, BlackoutHoldReason, BlackoutJobSpec, RegionBlackoutCoordinator,
    RegionPeerConfig, ReplicationGroup,
};
use rvisor_protocol::{Digest, JobId, JobTier, LeaderTerm, PreemptionOutcome};

fn digest(byte: u8) -> Digest {
    [byte; 32]
}

fn job_in_region(region_id: u8, local_shard: u16, sequence: u64) -> JobId {
    JobId::with_region(region_id, local_shard, sequence).expect("valid 80-bit region JobId")
}

fn peer(region_id: u16, region_name: &str, allow_sensitive_failover: bool) -> RegionPeerConfig {
    RegionPeerConfig {
        region_id,
        region_name: region_name.to_owned(),
        allow_sensitive_failover,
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

fn drain_region_event(sub: &rvisor_infra_membership::EventSubscription) -> RegionStatusEvent {
    match sub.try_recv() {
        Some(MembershipEvent::RegionStatusChanged(ev)) => ev,
        other => panic!("expected RegionStatusChanged event, got {other:?}"),
    }
}

#[test]
fn end_to_end_membership_lifecycle_drives_cordon_blackout_plan_and_recovery() {
    // Wire a real MembershipStateMachine + EventHub so all transitions go through
    // rvisor-infra-membership's state machine, epoch CAS, and RegionStatusEvent emission.
    let hub = Arc::new(EventHub::new());
    let sub = hub.subscribe();
    let mut sm = MembershipStateMachine::new(Arc::clone(&hub));
    let mut raft_index = 1u64;

    let mut coord = RegionBlackoutCoordinator::new(vec![ReplicationGroup {
        group_id: "na-primary".into(),
        members: vec![
            peer(1, "us-east-1", false),
            peer(3, "us-central-1", true),
            peer(2, "us-west-2", false),
        ],
    }])
    .expect("valid replication group");

    // Register all three regions as Healthy in membership and feed events into the coordinator.
    for (idx, name) in ["us-east-1", "us-west-2", "us-central-1"]
        .iter()
        .enumerate()
    {
        apply_membership_region_update(
            &mut sm,
            &mut raft_index,
            name,
            RegionState::Healthy,
            Some(0),
            1_000 + idx as u64,
            "initial registration",
        );
        let ev = drain_region_event(&sub);
        assert!(coord.apply_event(&ev));
    }

    assert!(coord.is_admitting_new_placements(1));
    assert!(coord.is_admitting_new_placements(2));
    assert!(coord.is_admitting_new_placements(3));
    assert_eq!(coord.region_state(1), RegionState::Healthy);

    let jobs = vec![
        // 4 reclaimable Move/Stop jobs with durable snapshots -> split evenly across peers 2 and 3.
        BlackoutJobSpec {
            job_id: job_in_region(1, 0, 101),
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Move,
            sensitive: false,
            has_durable_snapshot: true,
            last_manifest_digest: Some(digest(0x11)),
        },
        BlackoutJobSpec {
            job_id: job_in_region(1, 1, 102),
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Stop,
            sensitive: false,
            has_durable_snapshot: true,
            last_manifest_digest: Some(digest(0x22)),
        },
        BlackoutJobSpec {
            job_id: job_in_region(1, 2, 103),
            tier: JobTier::Batch,
            preemption_outcome: PreemptionOutcome::Move,
            sensitive: false,
            has_durable_snapshot: true,
            last_manifest_digest: Some(digest(0x33)),
        },
        BlackoutJobSpec {
            job_id: job_in_region(1, 3, 104),
            tier: JobTier::Batch,
            preemption_outcome: PreemptionOutcome::Stop,
            sensitive: false,
            has_durable_snapshot: true,
            last_manifest_digest: Some(digest(0x44)),
        },
        // Sensitive Spot job -> must go ONLY to peer 3 (allow_sensitive_failover = true).
        BlackoutJobSpec {
            job_id: job_in_region(1, 4, 105),
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Move,
            sensitive: true,
            has_durable_snapshot: true,
            last_manifest_digest: Some(digest(0x55)),
        },
        // OnDemand job -> ALWAYS held (OnDemandNoRollback) even with durable snapshot.
        BlackoutJobSpec {
            job_id: job_in_region(1, 5, 106),
            tier: JobTier::OnDemand,
            preemption_outcome: PreemptionOutcome::Move,
            sensitive: false,
            has_durable_snapshot: true,
            last_manifest_digest: Some(digest(0x66)),
        },
        // Spot + Terminate -> TerminateOnBlackout.
        BlackoutJobSpec {
            job_id: job_in_region(1, 6, 107),
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Terminate,
            sensitive: false,
            has_durable_snapshot: true,
            last_manifest_digest: Some(digest(0x77)),
        },
        // Batch + Terminate -> TerminateOnBlackout.
        BlackoutJobSpec {
            job_id: job_in_region(1, 7, 108),
            tier: JobTier::Batch,
            preemption_outcome: PreemptionOutcome::Terminate,
            sensitive: false,
            has_durable_snapshot: false,
            last_manifest_digest: None,
        },
        // Spot without durable snapshot flag -> NoDurableSnapshot.
        BlackoutJobSpec {
            job_id: job_in_region(1, 8, 109),
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Move,
            sensitive: false,
            has_durable_snapshot: false,
            last_manifest_digest: Some(digest(0x88)),
        },
        // Spot with missing manifest digest -> NoDurableSnapshot.
        BlackoutJobSpec {
            job_id: job_in_region(1, 9, 110),
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Stop,
            sensitive: false,
            has_durable_snapshot: true,
            last_manifest_digest: None,
        },
        // Foreign-region job (region 2) -> must be ignored when planning blackout for region 1.
        BlackoutJobSpec {
            job_id: job_in_region(2, 0, 999),
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Move,
            sensitive: false,
            has_durable_snapshot: true,
            last_manifest_digest: Some(digest(0x99)),
        },
    ];

    // 1. Healthy: plan_blackout is empty.
    assert!(coord.plan_blackout(1, &jobs).is_empty());

    // 2. Healthy -> Degraded: cordons new placements, but NO premature failover!
    apply_membership_region_update(
        &mut sm,
        &mut raft_index,
        "us-east-1",
        RegionState::Degraded,
        Some(1),
        2_000,
        "elevated 5xx",
    );
    let ev_degraded = drain_region_event(&sub);
    assert_eq!(ev_degraded.state, RegionState::Degraded);
    assert!(coord.apply_event(&ev_degraded));

    assert_eq!(coord.region_state(1), RegionState::Degraded);
    assert!(!coord.is_admitting_new_placements(1));
    assert!(coord.is_admitting_new_placements(2));
    assert!(coord.plan_blackout(1, &jobs).is_empty());
    assert_eq!(coord.stats().blackouts_entered, 0);

    // 3. Degraded -> Blackout: confirmed blackout produces deterministic failover plan.
    apply_membership_region_update(
        &mut sm,
        &mut raft_index,
        "us-east-1",
        RegionState::Blackout,
        Some(2),
        3_000,
        "regional power loss",
    );
    let ev_blackout = drain_region_event(&sub);
    assert_eq!(ev_blackout.state, RegionState::Blackout);
    assert!(coord.apply_event(&ev_blackout));

    assert_eq!(coord.region_state(1), RegionState::Blackout);
    assert!(!coord.is_admitting_new_placements(1));
    assert_eq!(coord.stats().blackouts_entered, 1);

    let plan = coord.plan_blackout(1, &jobs);
    assert_eq!(plan.region_id, 1);
    assert_eq!(plan.rescheduled_count, 5);
    assert_eq!(plan.held_count, 3);
    assert_eq!(plan.terminated_count, 2);
    assert_eq!(plan.actions.len(), 10);

    // Verify exact deterministic round-robin placement (peers sorted as [2, 3]) and policies.
    assert_eq!(
        plan.actions,
        vec![
            BlackoutAction::RescheduleToPeer {
                job_id: job_in_region(1, 0, 101),
                from_region_id: 1,
                target_region_id: 2,
                manifest_digest: digest(0x11),
            },
            BlackoutAction::RescheduleToPeer {
                job_id: job_in_region(1, 1, 102),
                from_region_id: 1,
                target_region_id: 3,
                manifest_digest: digest(0x22),
            },
            BlackoutAction::RescheduleToPeer {
                job_id: job_in_region(1, 2, 103),
                from_region_id: 1,
                target_region_id: 2,
                manifest_digest: digest(0x33),
            },
            BlackoutAction::RescheduleToPeer {
                job_id: job_in_region(1, 3, 104),
                from_region_id: 1,
                target_region_id: 3,
                manifest_digest: digest(0x44),
            },
            BlackoutAction::RescheduleToPeer {
                job_id: job_in_region(1, 4, 105),
                from_region_id: 1,
                target_region_id: 3, // sensitive -> peer 3 only
                manifest_digest: digest(0x55),
            },
            BlackoutAction::HoldInRegionBlackout {
                job_id: job_in_region(1, 5, 106),
                region_id: 1,
                reason: BlackoutHoldReason::OnDemandNoRollback,
            },
            BlackoutAction::TerminateOnBlackout {
                job_id: job_in_region(1, 6, 107),
                region_id: 1,
            },
            BlackoutAction::TerminateOnBlackout {
                job_id: job_in_region(1, 7, 108),
                region_id: 1,
            },
            BlackoutAction::HoldInRegionBlackout {
                job_id: job_in_region(1, 8, 109),
                region_id: 1,
                reason: BlackoutHoldReason::NoDurableSnapshot,
            },
            BlackoutAction::HoldInRegionBlackout {
                job_id: job_in_region(1, 9, 110),
                region_id: 1,
                reason: BlackoutHoldReason::NoDurableSnapshot,
            },
        ]
    );

    // 4. Blackout -> Recovering: stays cordoned, no failover actions, not yet recovered.
    apply_membership_region_update(
        &mut sm,
        &mut raft_index,
        "us-east-1",
        RegionState::Recovering,
        Some(3),
        4_000,
        "health probes passing",
    );
    let ev_recovering = drain_region_event(&sub);
    assert!(coord.apply_event(&ev_recovering));

    assert_eq!(coord.region_state(1), RegionState::Recovering);
    assert!(!coord.is_admitting_new_placements(1));
    assert!(coord.plan_blackout(1, &jobs).is_empty());
    assert_eq!(coord.stats().recoveries_completed, 0);

    // 5. Recovering -> Healthy: admission restored and recovery counter incremented.
    apply_membership_region_update(
        &mut sm,
        &mut raft_index,
        "us-east-1",
        RegionState::Healthy,
        Some(4),
        5_000,
        "recovery gate passed",
    );
    let ev_healthy = drain_region_event(&sub);
    assert!(coord.apply_event(&ev_healthy));

    assert_eq!(coord.region_state(1), RegionState::Healthy);
    assert!(coord.is_admitting_new_placements(1));
    assert!(coord.plan_blackout(1, &jobs).is_empty());

    let stats = coord.stats();
    assert_eq!(stats.events_applied, 7);
    assert_eq!(stats.blackouts_entered, 1);
    assert_eq!(stats.recoveries_completed, 1);
    assert_eq!(stats.jobs_rescheduled, 5);
    assert_eq!(stats.jobs_held, 3);
    assert_eq!(stats.jobs_terminated, 2);
}

#[test]
fn sensitive_job_held_when_no_healthy_peer_allows_sensitive_failover() {
    let mut coord = RegionBlackoutCoordinator::new(vec![ReplicationGroup {
        group_id: "na-restricted".into(),
        members: vec![
            peer(1, "us-east-1", true),
            peer(2, "us-west-2", false),
            peer(3, "us-central-1", false),
        ],
    }])
    .unwrap();

    coord.apply_event(&RegionStatusEvent {
        region_id: "us-east-1".into(),
        previous_state: Some(RegionState::Healthy),
        state: RegionState::Blackout,
        epoch: 1,
        updated_at_unix_ms: 1_000,
        reason: "blackout".into(),
    });

    let jobs = vec![
        BlackoutJobSpec {
            job_id: job_in_region(1, 0, 1),
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Move,
            sensitive: true,
            has_durable_snapshot: true,
            last_manifest_digest: Some(digest(0xAA)),
        },
        BlackoutJobSpec {
            job_id: job_in_region(1, 0, 2),
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Move,
            sensitive: false,
            has_durable_snapshot: true,
            last_manifest_digest: Some(digest(0xBB)),
        },
    ];

    let plan = coord.plan_blackout(1, &jobs);
    assert_eq!(plan.rescheduled_count, 1);
    assert_eq!(plan.held_count, 1);
    assert_eq!(plan.terminated_count, 0);
    assert_eq!(
        plan.actions,
        vec![
            BlackoutAction::HoldInRegionBlackout {
                job_id: job_in_region(1, 0, 1),
                region_id: 1,
                reason: BlackoutHoldReason::SensitiveIsolated,
            },
            BlackoutAction::RescheduleToPeer {
                job_id: job_in_region(1, 0, 2),
                from_region_id: 1,
                target_region_id: 2,
                manifest_digest: digest(0xBB),
            },
        ]
    );
}

#[test]
fn simultaneous_dual_region_blackout_yields_no_healthy_peer_without_crossing_groups() {
    let mut coord = RegionBlackoutCoordinator::new(vec![
        ReplicationGroup {
            group_id: "na".into(),
            members: vec![peer(1, "us-east-1", true), peer(2, "us-west-2", true)],
        },
        ReplicationGroup {
            group_id: "eu".into(),
            members: vec![peer(10, "eu-west-1", true)],
        },
    ])
    .unwrap();

    // Both regions in the NA replication group enter blackout simultaneously, while EU stays healthy.
    coord.apply_event(&RegionStatusEvent {
        region_id: "us-east-1".into(),
        previous_state: Some(RegionState::Healthy),
        state: RegionState::Blackout,
        epoch: 1,
        updated_at_unix_ms: 1_000,
        reason: "na outage 1".into(),
    });
    coord.apply_event(&RegionStatusEvent {
        region_id: "us-west-2".into(),
        previous_state: Some(RegionState::Healthy),
        state: RegionState::Blackout,
        epoch: 1,
        updated_at_unix_ms: 1_000,
        reason: "na outage 2".into(),
    });

    assert!(coord.healthy_peers(1).is_empty());
    assert!(coord.healthy_peers(2).is_empty());
    assert!(coord.is_admitting_new_placements(10));

    let jobs = vec![
        BlackoutJobSpec {
            job_id: job_in_region(1, 0, 1),
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Move,
            sensitive: false,
            has_durable_snapshot: true,
            last_manifest_digest: Some(digest(0x01)),
        },
        BlackoutJobSpec {
            job_id: job_in_region(1, 0, 2),
            tier: JobTier::Batch,
            preemption_outcome: PreemptionOutcome::Stop,
            sensitive: true,
            has_durable_snapshot: true,
            last_manifest_digest: Some(digest(0x02)),
        },
        BlackoutJobSpec {
            job_id: job_in_region(1, 0, 3),
            tier: JobTier::OnDemand,
            preemption_outcome: PreemptionOutcome::Move,
            sensitive: false,
            has_durable_snapshot: true,
            last_manifest_digest: Some(digest(0x03)),
        },
        BlackoutJobSpec {
            job_id: job_in_region(1, 0, 4),
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Terminate,
            sensitive: false,
            has_durable_snapshot: true,
            last_manifest_digest: Some(digest(0x04)),
        },
    ];

    let plan = coord.plan_blackout(1, &jobs);
    assert_eq!(plan.rescheduled_count, 0);
    assert_eq!(plan.held_count, 3);
    assert_eq!(plan.terminated_count, 1);
    assert_eq!(
        plan.actions,
        vec![
            BlackoutAction::HoldInRegionBlackout {
                job_id: job_in_region(1, 0, 1),
                region_id: 1,
                reason: BlackoutHoldReason::NoHealthyPeer,
            },
            BlackoutAction::HoldInRegionBlackout {
                job_id: job_in_region(1, 0, 2),
                region_id: 1,
                reason: BlackoutHoldReason::NoHealthyPeer,
            },
            BlackoutAction::HoldInRegionBlackout {
                job_id: job_in_region(1, 0, 3),
                region_id: 1,
                reason: BlackoutHoldReason::OnDemandNoRollback,
            },
            BlackoutAction::TerminateOnBlackout {
                job_id: job_in_region(1, 0, 4),
                region_id: 1,
            },
        ]
    );
}

#[test]
fn snapshot_reconciliation_via_membership_records_respects_epoch_fencing() {
    let hub = Arc::new(EventHub::new());
    let mut sm = MembershipStateMachine::new(Arc::clone(&hub));
    let mut raft_index = 1u64;

    apply_membership_region_update(
        &mut sm,
        &mut raft_index,
        "us-east-1",
        RegionState::Healthy,
        Some(0),
        1_000,
        "init",
    );
    apply_membership_region_update(
        &mut sm,
        &mut raft_index,
        "us-east-1",
        RegionState::Blackout,
        Some(1),
        2_000,
        "outage",
    );

    let mut coord = RegionBlackoutCoordinator::new(vec![ReplicationGroup {
        group_id: "na".into(),
        members: vec![peer(1, "us-east-1", false), peer(2, "us-west-2", false)],
    }])
    .unwrap();

    for rec in sm.list_region_statuses() {
        assert!(coord.apply_record(&rec));
    }
    assert_eq!(coord.region_state(1), RegionState::Blackout);
    assert!(!coord.is_admitting_new_placements(1));

    // Re-applying the same snapshot records at the same epoch is a fenced no-op.
    for rec in sm.list_region_statuses() {
        assert!(!coord.apply_record(&rec));
    }
    assert_eq!(coord.stats().events_applied, 1);
    assert_eq!(coord.stats().blackouts_entered, 1);
}
