use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::StateMachine;
use rvisor_protocol::{
    GpuClass, GpuSlotClass, HostArch, HostProbe, LeaderTerm, LeaseTerm, WireError,
};

use crate::codec::crc32;
use crate::error::MembershipError;
use crate::events::EventHub;
use crate::types::{
    DepartureReason, GroupId, Locality, MembershipEvent, RegionState, RegionStatusEvent,
    ReplicaEndpoint, ReplicaRole, WorkerStatus, validate_region_id, validate_region_reason,
};

use super::*;

fn sample_probe(reclaimable: bool) -> HostProbe {
    HostProbe {
        arch: HostArch::Arm64,
        cpu_feature_fingerprint: [0x11; 32],
        total_memory_mib: 65_536,
        total_cpu_millis: 16_000,
        has_kvm: true,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable,
        reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
        gpu_count: 1,
        kernel_major: 6,
        kernel_minor: 18,
        page_size_bytes: 4096,
        user_va_bits: 48,
        warden_build_digest: [0x22; 32],
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes: Vec::new(),
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    }
}

fn sample_join(
    identity: &str,
    listen_addr: &str,
    tunnel_addr: &str,
    probe: HostProbe,
) -> MembershipCommand {
    MembershipCommand::Join {
        negotiated_protocol_version: 1,
        identity: identity.into(),
        listen_addr: listen_addr.into(),
        tunnel_addr: tunnel_addr.into(),
        probe,
        locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        lease_duration_ms: 30_000,
        fence_margin_ms: 5_000,
        tunnel_key: [0xAA; 32],
        telemetry_interval_ms: 5_000,
    }
}

#[test]
fn monotonic_worker_id_and_rejoin_bumps_lease_term() {
    let hub = Arc::new(EventHub::new());
    let sub = hub.subscribe();
    let mut sm = MembershipStateMachine::new(Arc::clone(&hub));

    let cmd1 = sample_join("i-spot-001", "10.0.1.10:9000", "", sample_probe(true));
    let r1 = sm.apply(1, LeaderTerm(1), &cmd1.encode().unwrap());
    let j1 = decode_join_reply(1, LeaderTerm(1), &r1).unwrap();
    assert_eq!(j1.response.worker_id, 1);
    assert_eq!(j1.response.lease_term, LeaseTerm(1));
    assert_eq!(j1.record.status, WorkerStatus::Active);
    assert_eq!(
        sub.try_recv(),
        Some(MembershipEvent::WorkerJoined(j1.record.clone()))
    );

    // Second distinct worker gets WorkerId 2, LeaseTerm 2.
    let cmd2 = sample_join("i-ondemand-002", "10.0.1.11:9000", "", sample_probe(false));
    let r2 = sm.apply(2, LeaderTerm(1), &cmd2.encode().unwrap());
    let j2 = decode_join_reply(2, LeaderTerm(1), &r2).unwrap();
    assert_eq!(j2.response.worker_id, 2);
    assert_eq!(j2.response.lease_term, LeaseTerm(2));
    let _ = sub.try_recv();

    // Rejoining existing identity keeps WorkerId 1 and strictly bumps LeaseTerm -> 3.
    let mut cmd3 = sample_join("i-spot-001", "10.0.1.10:9001", "", sample_probe(true));
    if let MembershipCommand::Join {
        ref mut tunnel_key, ..
    } = cmd3
    {
        *tunnel_key = [0xCC; 32];
    }
    let r3 = sm.apply(3, LeaderTerm(1), &cmd3.encode().unwrap());
    let j3 = decode_join_reply(3, LeaderTerm(1), &r3).unwrap();
    assert_eq!(j3.response.worker_id, 1);
    assert_eq!(j3.response.lease_term, LeaseTerm(3));
    assert_eq!(j3.record.listen_addr, "10.0.1.10:9001");
    assert_eq!(j3.record.tunnel_key, [0xCC; 32]);
    assert_eq!(
        sub.try_recv(),
        Some(MembershipEvent::WorkerJoined(j3.record))
    );

    // Stale renewal under old LeaseTerm(1) is rejected.
    let stale_renew = MembershipCommand::RenewLease {
        worker_id: 1,
        lease_term: LeaseTerm(1),
        draining: false,
        drain_until_ms: 0,
    };
    let r4 = sm.apply(4, LeaderTerm(1), &stale_renew.encode().unwrap());
    assert!(matches!(
        decode_renew_reply(4, LeaderTerm(1), &r4),
        Err(MembershipError::StaleLeaseTerm {
            worker_id: 1,
            expected: LeaseTerm(3),
            actual: LeaseTerm(1),
        })
    ));
}

#[test]
fn renewal_fences_stale_expiry_sweep_and_draining_is_sticky() {
    let hub = Arc::new(EventHub::new());
    let sub = hub.subscribe();
    let mut sm = MembershipStateMachine::new(Arc::clone(&hub));

    let mut join = sample_join("w-1", "127.0.0.1:10001", "", sample_probe(true));
    if let MembershipCommand::Join {
        ref mut lease_duration_ms,
        ref mut fence_margin_ms,
        ..
    } = join
    {
        *lease_duration_ms = 500;
        *fence_margin_ms = 100;
    }
    sm.apply(1, LeaderTerm(1), &join.encode().unwrap());
    let _ = sub.try_recv();

    // Mark draining ("draining until T").
    let drain = MembershipCommand::MarkDraining {
        worker_id: 1,
        lease_term: LeaseTerm(1),
        drain_until_ms: 115_000,
    };
    let dr = sm.apply(2, LeaderTerm(1), &drain.encode().unwrap());
    let rec = decode_worker_record_reply(&dr).unwrap();
    assert_eq!(
        rec.status,
        WorkerStatus::Draining {
            drain_until_ms: 115_000
        }
    );
    assert_eq!(
        sub.try_recv(),
        Some(MembershipEvent::WorkerDraining {
            worker_id: 1,
            lease_term: LeaseTerm(1),
            drain_until_ms: 115_000,
        })
    );

    // Renewing with draining=false keeps worker draining (Draining is sticky until rejoin).
    let renew = MembershipCommand::RenewLease {
        worker_id: 1,
        lease_term: LeaseTerm(1),
        draining: false,
        drain_until_ms: 0,
    };
    let rr = sm.apply(3, LeaderTerm(1), &renew.encode().unwrap());
    let rout = decode_renew_reply(3, LeaderTerm(1), &rr).unwrap();
    assert_eq!(rout.lease_renewal_seq, 1);
    assert_eq!(
        rout.status,
        WorkerStatus::Draining {
            drain_until_ms: 115_000
        }
    );

    // Stale expiry sweep referencing expected_renewal_seq=0 must be a clean no-op.
    let stale_exp = MembershipCommand::ExpireLeases {
        candidates: vec![LeaseExpiryCandidate {
            worker_id: 1,
            lease_term: LeaseTerm(1),
            expected_renewal_seq: 0,
        }],
    };
    let er1 = sm.apply(4, LeaderTerm(1), &stale_exp.encode().unwrap());
    assert_eq!(decode_expire_reply(&er1).unwrap(), 0);
    assert!(sub.try_recv().is_none());
    assert!(!sm.get_worker(1).unwrap().status.is_departed());

    // Matching expiry sweep (expected_renewal_seq=1) departs the worker and emits event.
    let valid_exp = MembershipCommand::ExpireLeases {
        candidates: vec![LeaseExpiryCandidate {
            worker_id: 1,
            lease_term: LeaseTerm(1),
            expected_renewal_seq: 1,
        }],
    };
    let er2 = sm.apply(5, LeaderTerm(1), &valid_exp.encode().unwrap());
    assert_eq!(decode_expire_reply(&er2).unwrap(), 1);
    assert_eq!(
        sub.try_recv(),
        Some(MembershipEvent::WorkerDeparted {
            worker_id: 1,
            lease_term: LeaseTerm(1),
            reason: DepartureReason::LeaseExpired,
        })
    );
    assert_eq!(
        sm.get_worker(1).unwrap().status,
        WorkerStatus::Departed {
            reason: DepartureReason::LeaseExpired
        }
    );
}

#[test]
fn snapshot_roundtrip_preserves_workers_groups_and_detects_corruption() {
    let mut sm = MembershipStateMachine::default();
    let mut join = sample_join(
        "w-snap",
        "10.1.2.3:8080",
        "10.1.2.3:45000",
        sample_probe(false),
    );
    if let MembershipCommand::Join {
        ref mut locality, ..
    } = join
    {
        *locality = Locality::new("eu-central-1", "eu-central-1a", "vpc-eu");
    }
    sm.apply(1, LeaderTerm(1), &join.encode().unwrap());

    let group_id = GroupId::log_shard(7);
    let replicas = vec![
        ReplicaEndpoint {
            node_id: 1,
            raft_addr: "10.1.2.10:7001".into(),
            client_addr: "10.1.2.10:7101".into(),
            region_id: "eu-central-1".into(),
            az_id: "eu-central-1a".into(),
            role: ReplicaRole::Voter,
        },
        ReplicaEndpoint {
            node_id: 2,
            raft_addr: "10.1.2.11:7001".into(),
            client_addr: "10.1.2.11:7101".into(),
            region_id: "eu-central-1".into(),
            az_id: "eu-central-1b".into(),
            role: ReplicaRole::Learner,
        },
    ];
    let set_grp = MembershipCommand::SetGroupReplicas {
        group_id,
        replicas: replicas.clone(),
    };
    sm.apply(2, LeaderTerm(1), &set_grp.encode().unwrap());

    let snap = sm.encode_snapshot().unwrap();
    let mut restored = MembershipStateMachine::default();
    restored.restore_snapshot(&snap).unwrap();

    assert_eq!(restored.next_worker_id(), 2);
    assert_eq!(restored.next_lease_term(), LeaseTerm(2));
    assert_eq!(restored.last_applied_index(), 2);
    assert_eq!(restored.get_worker(1), sm.get_worker(1));
    assert_eq!(
        restored.get_group_replicas(group_id),
        Some(replicas.as_slice())
    );
    assert!(!restored.is_region_empty("eu-central-1"));
    assert!(restored.is_region_empty("us-east-1"));
    assert!(restored.local_lease_remaining(1, Instant::now()).is_some());

    // Corrupt a byte -> CRC-32 verification rejects snapshot cleanly.
    let mut bad = snap.clone();
    bad[12] ^= 0xFF;
    let mut fresh = MembershipStateMachine::default();
    assert!(fresh.restore_snapshot(&bad).is_err());
}

#[test]
fn join_command_and_snapshot_keep_the_capability_bits_in_the_byte_that_held_has_kvm() {
    let join = |has_kvm, vivid, vivid_partial_restore| {
        sample_join(
            "w-vivid",
            "10.1.2.3:8080",
            "",
            HostProbe {
                has_kvm,
                vivid,
                vivid_partial_restore,
                ..sample_probe(false)
            },
        )
    };

    let plain = join(false, false, false).encode().unwrap();
    let kvm = join(true, false, false).encode().unwrap();
    let differing: Vec<usize> = (0..plain.len()).filter(|&i| plain[i] != kvm[i]).collect();
    let [at] = differing[..] else {
        panic!("has_kvm changes {} bytes", differing.len());
    };
    assert_eq!((plain[at], kvm[at]), (0, 1));

    for (has_kvm, vivid, partial, byte) in [
        (false, false, false, 0),
        (true, false, false, 1),
        (true, true, false, 3),
        (true, true, true, 7),
    ] {
        let cmd = join(has_kvm, vivid, partial);
        let bytes = cmd.encode().unwrap();
        assert_eq!(bytes[at], byte);
        assert_eq!(MembershipCommand::decode(&bytes).unwrap(), cmd);
    }
    for byte in [2, 4, 8] {
        let mut bytes = kvm.clone();
        bytes[at] = byte;
        assert!(MembershipCommand::decode(&bytes).is_err(), "{byte}");
    }

    let mut sm = MembershipStateMachine::default();
    sm.apply(1, LeaderTerm(1), &join(true, true, true).encode().unwrap());
    let mut restored = MembershipStateMachine::default();
    restored
        .restore_snapshot(&sm.encode_snapshot().unwrap())
        .unwrap();
    let probe = &restored.get_worker(1).unwrap().probe;
    assert!(probe.has_kvm && probe.vivid && probe.vivid_partial_restore);
}

#[test]
fn restore_snapshot_disconnects_subscribers_and_fires_departure_hooks() {
    use crate::events::RecvTimeoutError;
    use std::sync::Mutex;

    let hub = Arc::new(EventHub::new());
    let mut sm = MembershipStateMachine::new(Arc::clone(&hub));

    for (idx, id) in [(1u64, "w1"), (2u64, "w2")] {
        let join = sample_join(id, &format!("10.0.0.{idx}:9000"), "", sample_probe(true));
        sm.apply(idx, LeaderTerm(1), &join.encode().unwrap());
    }

    // Snapshot a diverged leader state where worker 1 is CloudTerminated and worker 2 is absent.
    let mut leader_sm = MembershipStateMachine::default();
    let join1 = sample_join("w1", "10.0.0.1:9000", "", sample_probe(true));
    leader_sm.apply(1, LeaderTerm(1), &join1.encode().unwrap());
    leader_sm.apply(
        2,
        LeaderTerm(1),
        &MembershipCommand::MarkCloudTerminated {
            worker_id: 1,
            expected_lease_term: None,
        }
        .encode()
        .unwrap(),
    );
    let snap = leader_sm.encode_snapshot().unwrap();

    let sub = hub.subscribe();
    let departed: Arc<Mutex<Vec<(WorkerId, LeaseTerm, DepartureReason)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let departed_c = Arc::clone(&departed);
    hub.register_departure_hook(move |wid, lt, reason| {
        departed_c.lock().unwrap().push((wid, lt, reason));
    });

    sm.restore_snapshot(&snap).unwrap();

    assert_eq!(
        sub.recv_timeout(Duration::from_millis(50)),
        Err(RecvTimeoutError::Closed)
    );
    let recorded = departed.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            (1, LeaseTerm(1), DepartureReason::CloudTerminated),
            (2, LeaseTerm(2), DepartureReason::LeaseExpired),
        ]
    );

    // Hub remains open for new subscribers after snapshot install.
    let sub_after = hub.subscribe();
    assert_eq!(hub.subscriber_count(), 1);
    let join3 = sample_join("w3", "10.0.0.3:9000", "", sample_probe(false));
    sm.apply(3, LeaderTerm(2), &join3.encode().unwrap());
    assert!(matches!(
        sub_after.try_recv(),
        Some(MembershipEvent::WorkerJoined(rec)) if rec.worker_id == 2
    ));
}

#[test]
fn encode_invalid_reply_handles_multibyte_utf8_truncation_without_panic() {
    let huge_utf8 = "🦀".repeat(20_000);
    let encoded = encode_invalid_reply(&huge_utf8);
    match check_ok_reply(&encoded) {
        Err(MembershipError::InvalidRequest(msg)) => {
            assert!(msg.len() <= usize::from(u16::MAX));
            assert!(msg.ends_with('🦀'));
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
}

#[test]
fn mark_cloud_terminated_atomic_lease_term_fencing_and_strict_decode() {
    // 1. Single-version explicit tag codec validation.
    let unfenced = MembershipCommand::MarkCloudTerminated {
        worker_id: 42,
        expected_lease_term: None,
    };
    let unfenced_bytes = unfenced.encode().unwrap();
    // 1-byte tag + 8-byte worker_id + 1-byte explicit None tag (0).
    assert_eq!(unfenced_bytes.len(), 10);
    assert_eq!(
        MembershipCommand::decode(&unfenced_bytes).unwrap(),
        unfenced
    );

    // Legacy 9-byte payload missing the explicit optional lease_term tag is rejected.
    assert!(matches!(
        MembershipCommand::decode(&unfenced_bytes[..9]),
        Err(WireError::BufferTooShort { .. })
    ));

    let fenced = MembershipCommand::MarkCloudTerminated {
        worker_id: 42,
        expected_lease_term: Some(LeaseTerm(9)),
    };
    let fenced_bytes = fenced.encode().unwrap();
    assert_eq!(fenced_bytes.len(), 18);
    assert_eq!(MembershipCommand::decode(&fenced_bytes).unwrap(), fenced);

    let mut bad_tag = unfenced_bytes[..9].to_vec();
    bad_tag.push(2);
    assert!(matches!(
        MembershipCommand::decode(&bad_tag),
        Err(WireError::InvalidDiscriminant { .. })
    ));
    let mut truncated = unfenced_bytes[..9].to_vec();
    truncated.extend_from_slice(&[1, 0, 0]);
    assert!(matches!(
        MembershipCommand::decode(&truncated),
        Err(WireError::BufferTooShort { .. })
    ));
    let mut trailing = fenced_bytes.clone();
    trailing.push(0xFF);
    assert!(matches!(
        MembershipCommand::decode(&trailing),
        Err(WireError::TrailingBytes(1))
    ));

    // 2. State machine atomic fencing semantics.
    let hub = Arc::new(EventHub::new());
    let sub = hub.subscribe();
    let mut sm = MembershipStateMachine::new(Arc::clone(&hub));

    let join_cmd = |listen_addr: &str| sample_join("w-fenced", listen_addr, "", sample_probe(true));
    sm.apply(
        1,
        LeaderTerm(1),
        &join_cmd("10.0.0.1:9000").encode().unwrap(),
    );
    let r2 = sm.apply(
        2,
        LeaderTerm(1),
        &join_cmd("10.0.0.1:9001").encode().unwrap(),
    );
    let j2 = decode_join_reply(2, LeaderTerm(1), &r2).unwrap();
    assert_eq!(j2.record.worker_id, 1);
    assert_eq!(j2.record.lease_term, LeaseTerm(2));
    let _ = sub.try_recv();
    let _ = sub.try_recv();

    let apply_mct = |sm: &mut MembershipStateMachine, idx: u64, wid: u64, lt: Option<LeaseTerm>| {
        let cmd = MembershipCommand::MarkCloudTerminated {
            worker_id: wid,
            expected_lease_term: lt,
        };
        let reply = sm.apply(idx, LeaderTerm(1), &cmd.encode().unwrap());
        decode_worker_record_reply(&reply)
    };

    for bad_lt in [LeaseTerm(0), LeaseTerm(1), LeaseTerm(3)] {
        assert!(matches!(
            apply_mct(&mut sm, 3 + bad_lt.0, 1, Some(bad_lt)),
            Err(MembershipError::StaleLeaseTerm {
                worker_id: 1,
                expected: LeaseTerm(2),
                actual,
            }) if actual == bad_lt
        ));
        assert_eq!(sm.get_worker(1).unwrap().status, WorkerStatus::Active);
        assert!(sm.local_lease_remaining(1, Instant::now()).is_some());
        assert!(sub.try_recv().is_none());
    }

    let rec = apply_mct(&mut sm, 10, 1, Some(LeaseTerm(2))).unwrap();
    assert_eq!(
        rec.status,
        WorkerStatus::Departed {
            reason: DepartureReason::CloudTerminated
        }
    );
    assert!(sm.local_lease_remaining(1, Instant::now()).is_none());
    assert_eq!(
        sub.try_recv(),
        Some(MembershipEvent::WorkerDeparted {
            worker_id: 1,
            lease_term: LeaseTerm(2),
            reason: DepartureReason::CloudTerminated,
        })
    );

    // Idempotent retry on exact departed LeaseTerm(2) and unfenced None; mismatched term fails.
    assert_eq!(apply_mct(&mut sm, 11, 1, Some(LeaseTerm(2))).unwrap(), rec);
    assert!(sub.try_recv().is_none());
    assert_eq!(apply_mct(&mut sm, 12, 1, None).unwrap(), rec);
    assert!(sub.try_recv().is_none());
    assert!(matches!(
        apply_mct(&mut sm, 13, 1, Some(LeaseTerm(1))),
        Err(MembershipError::StaleLeaseTerm {
            worker_id: 1,
            expected: LeaseTerm(2),
            actual: LeaseTerm(1),
        })
    ));

    // Rejoin bumps LeaseTerm -> 3; replaying old LeaseTerm(2) is fenced cleanly.
    let r3 = sm.apply(
        14,
        LeaderTerm(1),
        &join_cmd("10.0.0.1:9002").encode().unwrap(),
    );
    let j3 = decode_join_reply(14, LeaderTerm(1), &r3).unwrap();
    assert_eq!(j3.record.lease_term, LeaseTerm(3));
    let _ = sub.try_recv();

    assert!(matches!(
        apply_mct(&mut sm, 15, 1, Some(LeaseTerm(2))),
        Err(MembershipError::StaleLeaseTerm {
            worker_id: 1,
            expected: LeaseTerm(3),
            actual: LeaseTerm(2),
        })
    ));
    assert_eq!(sm.get_worker(1).unwrap().status, WorkerStatus::Active);
    assert!(sub.try_recv().is_none());
}

#[test]
fn region_state_transitions_and_validation() {
    for (raw, expected, name) in [
        (1u8, RegionState::Healthy, "healthy"),
        (2u8, RegionState::Degraded, "degraded"),
        (3u8, RegionState::Blackout, "blackout"),
        (4u8, RegionState::Recovering, "recovering"),
    ] {
        assert_eq!(RegionState::from_u8(raw).unwrap(), expected);
        assert_eq!(expected.as_u8(), raw);
        assert_eq!(expected.as_str(), name);
        assert_eq!(expected.to_string(), name);
    }
    for bad in [0u8, 5, 255] {
        assert!(matches!(
            RegionState::from_u8(bad),
            Err(WireError::InvalidDiscriminant { .. })
        ));
    }

    use RegionState::{Blackout, Degraded, Healthy, Recovering};
    let allowed = [
        (Healthy, Healthy, true),
        (Healthy, Degraded, true),
        (Healthy, Blackout, true),
        (Healthy, Recovering, false),
        (Degraded, Healthy, true),
        (Degraded, Degraded, true),
        (Degraded, Blackout, true),
        (Degraded, Recovering, false),
        (Blackout, Healthy, false),
        (Blackout, Degraded, false),
        (Blackout, Blackout, true),
        (Blackout, Recovering, true),
        (Recovering, Healthy, true),
        (Recovering, Degraded, true),
        (Recovering, Blackout, true),
        (Recovering, Recovering, true),
    ];
    for (from, to, expect) in allowed {
        assert_eq!(
            from.can_transition_to(to),
            expect,
            "transition {from} -> {to}"
        );
    }

    assert!(validate_region_id("us-east-1").is_ok());
    assert!(validate_region_id("eu_central-2").is_ok());
    assert!(validate_region_id(&"a".repeat(64)).is_ok());
    assert!(validate_region_id("").is_err());
    assert!(validate_region_id(&"a".repeat(65)).is_err());
    assert!(validate_region_id("US-EAST-1").is_err());
    assert!(validate_region_id("us east 1").is_err());
    assert!(validate_region_id("us/east-1").is_err());

    assert!(validate_region_reason("").is_ok());
    assert!(validate_region_reason(&"r".repeat(256)).is_ok());
    assert!(validate_region_reason(&"r".repeat(257)).is_err());
}

#[test]
fn region_status_lifecycle_epoch_cas_and_events() {
    let hub = Arc::new(EventHub::new());
    let sub = hub.subscribe();
    let mut sm = MembershipStateMachine::new(Arc::clone(&hub));

    let mut next_idx = 1u64;
    let mut apply_update = |sm: &mut MembershipStateMachine,
                            region_id: &str,
                            state: RegionState,
                            expected_epoch: Option<u64>,
                            reason: &str| {
        let idx = next_idx;
        next_idx += 1;
        let cmd = MembershipCommand::UpdateRegionStatus {
            region_id: region_id.to_owned(),
            state,
            expected_epoch,
            updated_at_unix_ms: idx * 1000,
            reason: reason.to_owned(),
        };
        let encoded = cmd.encode().unwrap();
        assert_eq!(MembershipCommand::decode(&encoded).unwrap(), cmd);
        let reply = sm.apply(idx, LeaderTerm(1), &encoded);
        decode_region_status_reply(&reply)
    };

    assert!(matches!(
        apply_update(&mut sm, "us-east-1", RegionState::Healthy, Some(1), "init"),
        Err(MembershipError::RegionEpochConflict {
            region_id,
            current_epoch: 0,
            expected_epoch: 1,
        }) if region_id == "us-east-1"
    ));
    assert!(sm.get_region_status("us-east-1").is_none());
    assert!(sub.try_recv().is_none());

    let r1 = apply_update(&mut sm, "us-east-1", RegionState::Healthy, Some(0), "init").unwrap();
    assert_eq!((r1.epoch, r1.state), (1, RegionState::Healthy));
    assert_eq!(
        sub.try_recv(),
        Some(MembershipEvent::RegionStatusChanged(RegionStatusEvent {
            region_id: "us-east-1".into(),
            previous_state: None,
            state: RegionState::Healthy,
            epoch: 1,
            updated_at_unix_ms: 2000,
            reason: "init".into(),
        }))
    );

    assert!(matches!(
        apply_update(&mut sm, "us-east-1", RegionState::Degraded, Some(0), "s"),
        Err(MembershipError::RegionEpochConflict {
            current_epoch: 1,
            expected_epoch: 0,
            ..
        })
    ));
    assert!(sub.try_recv().is_none());

    let r2 = apply_update(&mut sm, "us-east-1", RegionState::Degraded, Some(1), "5xx").unwrap();
    assert_eq!(r2.epoch, 2);
    let _ = sub.try_recv();
    let r3 = apply_update(&mut sm, "us-east-1", RegionState::Blackout, Some(2), "cut").unwrap();
    assert_eq!(r3.epoch, 3);
    let _ = sub.try_recv();

    for forbidden in [RegionState::Healthy, RegionState::Degraded] {
        assert!(matches!(
            apply_update(&mut sm, "us-east-1", forbidden, Some(3), "skip"),
            Err(MembershipError::InvalidRegionTransition {
                from: RegionState::Blackout,
                to,
                ..
            }) if to == forbidden
        ));
        assert_eq!(sm.get_region_status("us-east-1").unwrap().epoch, 3);
        assert!(sub.try_recv().is_none());
    }

    let r4 = apply_update(&mut sm, "us-east-1", RegionState::Blackout, Some(3), "ok").unwrap();
    assert_eq!(r4.epoch, 4);
    let _ = sub.try_recv();
    let r5 = apply_update(&mut sm, "us-east-1", RegionState::Recovering, Some(4), "ok").unwrap();
    assert_eq!(r5.epoch, 5);
    let _ = sub.try_recv();
    let r6 = apply_update(&mut sm, "us-east-1", RegionState::Healthy, Some(5), "up").unwrap();
    assert_eq!(r6.epoch, 6);
    assert_eq!(
        sub.try_recv(),
        Some(MembershipEvent::RegionStatusChanged(RegionStatusEvent {
            region_id: "us-east-1".into(),
            previous_state: Some(RegionState::Recovering),
            state: RegionState::Healthy,
            epoch: 6,
            updated_at_unix_ms: r6.updated_at_unix_ms,
            reason: "up".into(),
        }))
    );

    let reu = apply_update(&mut sm, "eu-west-1", RegionState::Blackout, None, "out").unwrap();
    assert_eq!(reu.epoch, 1);
    let _ = sub.try_recv();

    assert!(matches!(
        apply_update(&mut sm, "BAD REGION!", RegionState::Healthy, None, ""),
        Err(MembershipError::InvalidRequest(_))
    ));
    let long_reason = "x".repeat(257);
    assert!(matches!(
        apply_update(
            &mut sm,
            "ap-south-1",
            RegionState::Healthy,
            None,
            &long_reason
        ),
        Err(MembershipError::InvalidRequest(_))
    ));
    assert!(sub.try_recv().is_none());
}

#[test]
fn region_status_snapshot_roundtrip_and_missing_regions_count_rejected() {
    let join = sample_join("w-empty-regions", "10.0.0.1:9000", "", sample_probe(false));

    // 1. Snapshot with zero regions still carries an explicit `region_count = 0`.
    let mut empty_regions_sm = MembershipStateMachine::default();
    empty_regions_sm.apply(1, LeaderTerm(1), &join.encode().unwrap());
    let snap_no_regions = empty_regions_sm.encode_snapshot().unwrap();
    // Last 8 bytes are [region_count: u32 = 0, crc32: u32].
    let body_len = snap_no_regions.len() - 4;
    assert_eq!(
        u32::from_le_bytes(snap_no_regions[body_len - 4..body_len].try_into().unwrap()),
        0
    );

    // 2. Snapshot with populated regions round-trips cleanly.
    let mut sm = MembershipStateMachine::default();
    sm.apply(1, LeaderTerm(1), &join.encode().unwrap());
    for (idx, (reg, st, ts, reason)) in [
        (
            2u64,
            ("us-east-1", RegionState::Blackout, 1000u64, "outage"),
        ),
        (
            3u64,
            ("eu-west-1", RegionState::Degraded, 2000u64, "high latency"),
        ),
        (4u64, ("ap-south-1", RegionState::Healthy, 3000u64, "ok")),
    ] {
        let cmd = MembershipCommand::UpdateRegionStatus {
            region_id: reg.into(),
            state: st,
            expected_epoch: None,
            updated_at_unix_ms: ts,
            reason: reason.into(),
        };
        sm.apply(idx, LeaderTerm(1), &cmd.encode().unwrap());
    }

    let snap_with_regions = sm.encode_snapshot().unwrap();
    assert!(snap_with_regions.len() > snap_no_regions.len());

    let mut restored = MembershipStateMachine::default();
    restored.restore_snapshot(&snap_with_regions).unwrap();
    let listed = restored.list_region_statuses();
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[0].region_id, "ap-south-1");
    assert_eq!(listed[1].region_id, "eu-west-1");
    assert_eq!(listed[2].region_id, "us-east-1");
    assert_eq!(listed[2].state, RegionState::Blackout);
    assert_eq!(listed[2].epoch, 1);
    assert_eq!(listed[2].reason, "outage");

    // 3. Restoring a snapshot with explicit region_count = 0 clears regions cleanly.
    restored.restore_snapshot(&snap_no_regions).unwrap();
    assert!(restored.list_region_statuses().is_empty());
    assert!(restored.get_region_status("us-east-1").is_none());
    assert_eq!(restored.worker_count(), 1);

    // 4. Legacy-style snapshot missing the trailing explicit `region_count` u32 (even with valid CRC)
    //    is rejected cleanly instead of silently defaulting to empty regions.
    let mut legacy_no_region_count = snap_no_regions[..body_len - 4].to_vec();
    let crc = crc32(&legacy_no_region_count);
    legacy_no_region_count.extend_from_slice(&crc.to_le_bytes());
    let mut fresh = MembershipStateMachine::default();
    assert!(
        fresh.restore_snapshot(&legacy_no_region_count).is_err(),
        "snapshot missing explicit region_count must be rejected"
    );

    // 5. Corrupting a byte inside the regions section fails CRC-32 cleanly.
    let mut corrupted = snap_with_regions;
    let idx = corrupted.len() - 6;
    corrupted[idx] ^= 0x55;
    assert!(fresh.restore_snapshot(&corrupted).is_err());
}

#[test]
fn gpu_classes_command_and_snapshot_roundtrip() {
    let gpu_classes = vec![
        GpuSlotClass {
            class: GpuClass {
                pci_vendor_id: 0x10de,
                pci_device_id: 0x2330,
                memory_mib: 81_920,
                driver_version: "580.105.08".into(),
                mig_profile: String::new(),
            },
            model: "NVIDIA H100 80GB HBM3".into(),
            count: 4,
        },
        GpuSlotClass {
            class: GpuClass {
                pci_vendor_id: 0x10de,
                pci_device_id: 0x2330,
                memory_mib: 81_920,
                driver_version: "580.105.08".into(),
                mig_profile: "1g.10gb".into(),
            },
            model: "NVIDIA H100 80GB HBM3".into(),
            count: 7,
        },
    ];

    let cpu_join = sample_join("w-cpu", "10.0.0.1:9000", "", sample_probe(false));
    let cpu_bytes = cpu_join.encode().unwrap();
    assert_eq!(MembershipCommand::decode(&cpu_bytes).unwrap(), cpu_join);

    let mut gpu_probe = sample_probe(false);
    gpu_probe.gpu_count = 5;
    gpu_probe.gpu_classes = gpu_classes.clone();
    let gpu_join = sample_join("w-gpu", "10.0.0.2:9000", "", gpu_probe);
    let gpu_bytes = gpu_join.encode().unwrap();
    assert!(gpu_bytes.len() > cpu_bytes.len());
    assert_eq!(MembershipCommand::decode(&gpu_bytes).unwrap(), gpu_join);

    let mut sm = MembershipStateMachine::default();
    let cpu_reply = sm.apply(1, LeaderTerm(1), &cpu_bytes);
    let cpu_outcome = decode_join_reply(1, LeaderTerm(1), &cpu_reply).unwrap();
    assert!(cpu_outcome.record.probe.gpu_classes.is_empty());
    let snap_without_gpu = sm.encode_snapshot().unwrap();

    let gpu_reply = sm.apply(2, LeaderTerm(1), &gpu_bytes);
    let gpu_outcome = decode_join_reply(2, LeaderTerm(1), &gpu_reply).unwrap();
    assert_eq!(gpu_outcome.record.probe.gpu_classes, gpu_classes);

    let cordon_cmd = MembershipCommand::MarkCordoned {
        worker_id: gpu_outcome.record.worker_id,
        lease_term: gpu_outcome.record.lease_term,
    };
    let cordon_reply = sm.apply(3, LeaderTerm(1), &cordon_cmd.encode().unwrap());
    let cordoned = decode_worker_record_reply(&cordon_reply).unwrap();
    assert_eq!(cordoned.probe.gpu_classes, gpu_classes);

    // Snapshot round-trip without regions preserves gpu_classes.
    let snap_gpu_no_regions = sm.encode_snapshot().unwrap();
    let mut restored = MembershipStateMachine::default();
    restored.restore_snapshot(&snap_gpu_no_regions).unwrap();
    assert!(restored.list_region_statuses().is_empty());
    let gpu_wid = gpu_outcome.record.worker_id;
    let cpu_wid = cpu_outcome.record.worker_id;
    let g1 = &restored.get_worker(gpu_wid).unwrap().probe.gpu_classes;
    let c1 = &restored.get_worker(cpu_wid).unwrap().probe.gpu_classes;
    assert_eq!(g1, &gpu_classes);
    assert!(c1.is_empty());

    // Snapshot round-trip WITH regions preserves both regions and gpu_classes.
    let region_cmd = MembershipCommand::UpdateRegionStatus {
        region_id: "us-west-2".into(),
        state: RegionState::Healthy,
        expected_epoch: None,
        updated_at_unix_ms: 42,
        reason: "ok".into(),
    };
    sm.apply(4, LeaderTerm(1), &region_cmd.encode().unwrap());
    let snap_gpu_with_regions = sm.encode_snapshot().unwrap();
    let mut restored2 = MembershipStateMachine::default();
    restored2.restore_snapshot(&snap_gpu_with_regions).unwrap();
    assert_eq!(restored2.list_region_statuses().len(), 1);
    let g2 = &restored2.get_worker(gpu_wid).unwrap().probe.gpu_classes;
    assert_eq!(g2, &gpu_classes);

    // Restoring snapshot with zero-gpu-class worker succeeds cleanly.
    restored2.restore_snapshot(&snap_without_gpu).unwrap();
    assert_eq!(restored2.worker_count(), 1);
    let c2 = &restored2.get_worker(cpu_wid).unwrap().probe.gpu_classes;
    assert!(c2.is_empty());
}

#[test]
fn tunnel_addr_validation_snapshot_and_unsupported_version_refusal() {
    let mut sm = MembershipStateMachine::default();

    let mut next_log_idx = 1u64;
    for bad in [
        "not-an-addr",
        "localhost:45000",
        "10.0.0.1",
        "0.0.0.0:45000",
        "[::]:45000",
        "[::ffff:0.0.0.0]:45000",
        "10.0.0.1:0",
        "[fd00::1]:0",
    ] {
        let cmd = sample_join("w-bad", "10.0.0.1:9000", bad, sample_probe(false));
        let log_idx = next_log_idx;
        next_log_idx += 1;
        let reply = sm.apply(log_idx, LeaderTerm(1), &cmd.encode().unwrap());
        let err = decode_join_reply(log_idx, LeaderTerm(1), &reply)
            .expect_err("invalid tunnel_addr must be refused");
        match err {
            MembershipError::InvalidRequest(msg) => {
                assert!(
                    msg.contains("tunnel_addr"),
                    "error for {bad:?} must name tunnel_addr, got {msg:?}"
                );
            }
            other => panic!("expected InvalidRequest for {bad:?}, got {other:?}"),
        }
        assert_eq!(sm.worker_count(), 0);
    }

    for (idx, (id, addr)) in [
        ("w-v4", "10.0.0.7:45000"),
        ("w-v6", "[fd00::7]:45000"),
        ("w-none", ""),
    ]
    .into_iter()
    .enumerate()
    {
        let cmd = sample_join(
            id,
            &format!("10.0.0.{}:9000", idx + 1),
            addr,
            sample_probe(false),
        );
        let log_idx = next_log_idx;
        next_log_idx += 1;
        let reply = sm.apply(log_idx, LeaderTerm(1), &cmd.encode().unwrap());
        let out = decode_join_reply(log_idx, LeaderTerm(1), &reply).unwrap();
        assert_eq!(out.record.tunnel_addr, addr);
    }

    let snap = sm.encode_snapshot().unwrap();
    let mut restored = MembershipStateMachine::default();
    restored.restore_snapshot(&snap).unwrap();
    assert_eq!(
        restored.get_worker(1).unwrap().tunnel_addr,
        "10.0.0.7:45000"
    );
    assert_eq!(
        restored.get_worker(2).unwrap().tunnel_addr,
        "[fd00::7]:45000"
    );
    assert_eq!(restored.get_worker(3).unwrap().tunnel_addr, "");

    // Legacy v1, v2, and future v4 RVMS snapshots are all refused now that SNAPSHOT_VERSION = 3.
    for bad_ver in [1u16, 2, SNAPSHOT_VERSION + 1] {
        let mut bad_snap = snap.clone();
        let body_len = bad_snap.len() - 4;
        bad_snap[4..6].copy_from_slice(&bad_ver.to_le_bytes());
        let crc = crc32(&bad_snap[..body_len]);
        bad_snap[body_len..].copy_from_slice(&crc.to_le_bytes());
        let err = restored
            .restore_snapshot(&bad_snap)
            .expect_err("unsupported RVMS snapshot version must be refused");
        assert!(
            err.contains(&format!(
                "unsupported membership snapshot version: {bad_ver}"
            )),
            "expected unsupported version {bad_ver} error, got {err:?}"
        );
    }
}
