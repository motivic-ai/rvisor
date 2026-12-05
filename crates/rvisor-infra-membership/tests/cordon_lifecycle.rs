#![forbid(unsafe_code)]

//! Integration tests for ops-only `WorkerStatus::Cordoned` vs `WorkerStatus::Draining`
//! across Raft replication, `"RVMB"` TCP RPCs, `EventHub` push delivery, lease-term
//! fencing, and snapshot/restore persistence.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, StateMachine, WalDurability};
use rvisor_infra_membership::{
    DepartureReason, EventHub, Locality, MembershipClient, MembershipCommand, MembershipConfig,
    MembershipError, MembershipEvent, MembershipMessage, MembershipNode, MembershipServer,
    MembershipStateMachine, RpcErrorCode, WorkerStatus,
};
use rvisor_protocol::{HostArch, HostProbe, JoinRequest, LeaderTerm, LeaseTerm, PROTOCOL_VERSION};

fn sample_probe(reclaimable: bool) -> HostProbe {
    HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [0x42; 32],
        total_memory_mib: 16_384,
        total_cpu_millis: 8_000,
        has_kvm: true,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable,
        reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
        gpu_count: 0,
        kernel_major: 6,
        kernel_minor: 18,
        page_size_bytes: 4096,
        user_va_bits: 47,
        warden_build_digest: [0xAB; 32],
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes: Vec::new(),
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    }
}

fn sample_join(identity: &str, port: u16, reclaimable: bool) -> JoinRequest {
    JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: identity.into(),
        listen_addr: format!("127.0.0.1:{port}"),
        tunnel_addr: String::new(),
        probe: sample_probe(reclaimable),
    }
}

struct TestCluster {
    nodes: Vec<Arc<MembershipNode>>,
    servers: Vec<MembershipServer>,
}

impl TestCluster {
    fn spawn(count: usize) -> Self {
        let mut bounds = Vec::with_capacity(count);
        let mut voters = Vec::with_capacity(count);
        for i in 1..=count {
            let b = MembershipNode::bind_ephemeral().expect("bind raft");
            voters.push((i as u64, b.addr));
            bounds.push(b);
        }
        let cluster_cfg = ClusterConfig::voters_only(voters);
        let mut nodes = Vec::with_capacity(count);
        let mut servers = Vec::with_capacity(count);
        for (idx, bound) in bounds.into_iter().enumerate() {
            let id = (idx + 1) as u64;
            let raft_cfg = RaftConfig::new(id, cluster_cfg.clone(), WalDurability::InMemory, None);
            let node = Arc::new(
                MembershipNode::spawn(MembershipConfig::default(), raft_cfg, Some(bound))
                    .expect("spawn membership node"),
            );
            let server =
                MembershipServer::bind_ephemeral(Arc::clone(&node)).expect("bind rvmb server");
            nodes.push(node);
            servers.push(server);
        }

        let dl = Instant::now() + Duration::from_secs(5);
        while !nodes.iter().any(|n| n.is_leader()) && Instant::now() < dl {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            nodes.iter().any(|n| n.is_leader()),
            "cluster must elect a leader"
        );
        Self { nodes, servers }
    }

    fn leader_idx(&self) -> usize {
        self.nodes
            .iter()
            .position(|n| n.is_leader())
            .expect("leader must exist")
    }

    fn shutdown(&self) {
        for s in &self.servers {
            s.shutdown();
        }
        for n in &self.nodes {
            n.shutdown();
        }
    }
}

#[test]
fn cordon_uncordon_drain_lifecycle_over_cluster_rpc_and_events() {
    let cluster = TestCluster::spawn(3);
    let leader_idx = cluster.leader_idx();
    let leader = &cluster.nodes[leader_idx];
    let leader_addr = cluster.servers[leader_idx].local_addr();

    let local_sub = leader.subscribe();
    let mut remote_stream = MembershipClient::connect(leader_addr)
        .expect("connect subscriber")
        .subscribe_events(false)
        .expect("subscribe events");

    let mut client = MembershipClient::connect(leader_addr).expect("connect rpc client");

    // 1. Join worker -> Active.
    let joined = client
        .join_with_locality(
            sample_join("cordon-worker-1", 43001, true),
            Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        )
        .expect("join worker");
    let wid = joined.record.worker_id;
    let lt = joined.record.lease_term;
    assert_eq!(joined.record.status, WorkerStatus::Active);

    assert!(matches!(
        local_sub.recv_timeout(Duration::from_secs(2)).expect("local join ev"),
        MembershipEvent::WorkerJoined(ref r) if r.worker_id == wid
    ));
    assert!(matches!(
        remote_stream.recv_timeout(Duration::from_secs(2)).expect("remote join ev"),
        MembershipEvent::WorkerJoined(ref r) if r.worker_id == wid
    ));

    // 2. Active -> Cordoned via RPC.
    let cordoned = client.mark_cordoned(wid, lt).expect("mark_cordoned");
    assert_eq!(cordoned.status, WorkerStatus::Cordoned);
    assert!(cordoned.status.is_cordoned());
    assert!(!cordoned.status.is_draining());
    assert!(!cordoned.status.is_active());

    let expected_cordon_ev = MembershipEvent::WorkerCordoned {
        worker_id: wid,
        lease_term: lt,
    };
    assert_eq!(
        local_sub
            .recv_timeout(Duration::from_secs(2))
            .expect("local cordon ev"),
        expected_cordon_ev
    );
    assert_eq!(
        remote_stream
            .recv_timeout(Duration::from_secs(2))
            .expect("remote cordon ev"),
        expected_cordon_ev
    );

    // 3. Idempotent mark_cordoned emits no duplicate event.
    let cordoned_again = client
        .mark_cordoned(wid, lt)
        .expect("idempotent mark_cordoned");
    assert_eq!(cordoned_again.status, WorkerStatus::Cordoned);
    assert!(local_sub.try_recv().is_none());

    // 4. Lease renewal while Cordoned preserves WorkerStatus::Cordoned.
    let renewed = client
        .renew_lease(wid, lt, false, 0)
        .expect("renew lease while cordoned");
    assert_eq!(renewed.status, WorkerStatus::Cordoned);
    assert_eq!(renewed.lease_renewal_seq, 1);

    // 5. subscribe_events(true) replays WorkerJoined + WorkerCordoned for cordoned worker.
    let mut replay_stream = MembershipClient::connect(leader_addr)
        .expect("connect replay subscriber")
        .subscribe_events(true)
        .expect("subscribe with initial workers");
    let ev1 = replay_stream
        .recv_timeout(Duration::from_secs(2))
        .expect("replay join");
    let ev2 = replay_stream
        .recv_timeout(Duration::from_secs(2))
        .expect("replay cordon");
    assert!(matches!(
        ev1,
        MembershipEvent::WorkerJoined(ref r) if r.worker_id == wid && r.status == WorkerStatus::Cordoned
    ));
    assert_eq!(ev2, expected_cordon_ev);
    replay_stream.close();

    // 6. Cordoned -> Active (uncordon) without rejoin.
    let uncordoned = client.uncordon_worker(wid, lt).expect("uncordon_worker");
    assert_eq!(uncordoned.status, WorkerStatus::Active);
    assert_eq!(uncordoned.lease_term, lt);

    let expected_uncordon_ev = MembershipEvent::WorkerUncordoned {
        worker_id: wid,
        lease_term: lt,
    };
    assert_eq!(
        local_sub
            .recv_timeout(Duration::from_secs(2))
            .expect("local uncordon ev"),
        expected_uncordon_ev
    );
    assert_eq!(
        remote_stream
            .recv_timeout(Duration::from_secs(2))
            .expect("remote uncordon ev"),
        expected_uncordon_ev
    );

    // 7. Idempotent uncordon_worker when already Active emits no duplicate event.
    let uncordoned_again = client
        .uncordon_worker(wid, lt)
        .expect("idempotent uncordon");
    assert_eq!(uncordoned_again.status, WorkerStatus::Active);
    assert!(local_sub.try_recv().is_none());

    // 8. Re-cordon then escalate Cordoned -> Draining (spot reclaim / upgrade).
    let rec = client.mark_cordoned(wid, lt).expect("re-cordon");
    assert_eq!(rec.status, WorkerStatus::Cordoned);
    assert_eq!(
        local_sub
            .recv_timeout(Duration::from_secs(2))
            .expect("local re-cordon ev"),
        expected_cordon_ev
    );
    assert_eq!(
        remote_stream
            .recv_timeout(Duration::from_secs(2))
            .expect("remote re-cordon ev"),
        expected_cordon_ev
    );

    let draining = client
        .mark_draining(wid, lt, 60_000)
        .expect("escalate Cordoned -> Draining");
    assert_eq!(
        draining.status,
        WorkerStatus::Draining {
            drain_until_ms: 60_000
        }
    );
    let expected_drain_ev = MembershipEvent::WorkerDraining {
        worker_id: wid,
        lease_term: lt,
        drain_until_ms: 60_000,
    };
    assert_eq!(
        local_sub
            .recv_timeout(Duration::from_secs(2))
            .expect("local drain ev"),
        expected_drain_ev
    );
    assert_eq!(
        remote_stream
            .recv_timeout(Duration::from_secs(2))
            .expect("remote drain ev"),
        expected_drain_ev
    );

    // 9. Reject Draining -> Cordoned and Draining -> Active (cannot downgrade draining worker!).
    let err_cordon = client
        .mark_cordoned(wid, lt)
        .expect_err("Draining -> Cordoned must be rejected");
    assert!(
        matches!(
            err_cordon,
            MembershipError::Remote {
                code: RpcErrorCode::InvalidRequest,
                ..
            }
        ),
        "expected InvalidRequest for Draining -> Cordoned, got {err_cordon:?}"
    );
    let err_uncordon = client
        .uncordon_worker(wid, lt)
        .expect_err("Draining -> Active must be rejected");
    assert!(
        matches!(
            err_uncordon,
            MembershipError::Remote {
                code: RpcErrorCode::InvalidRequest,
                ..
            }
        ),
        "expected InvalidRequest for Draining -> Active, got {err_uncordon:?}"
    );

    // 10. Stale lease_term fencing (both lower and higher bogus terms).
    let stale_cordon = client
        .mark_cordoned(wid, LeaseTerm(lt.0 + 1))
        .expect_err("stale lease_term must fail");
    assert!(matches!(
        stale_cordon,
        MembershipError::Remote {
            code: RpcErrorCode::StaleLeaseTerm,
            ..
        }
    ));
    let stale_uncordon = client
        .uncordon_worker(wid, LeaseTerm(0))
        .expect_err("stale lease_term must fail");
    assert!(matches!(
        stale_uncordon,
        MembershipError::Remote {
            code: RpcErrorCode::StaleLeaseTerm,
            ..
        }
    ));

    // 11. Reject Departed -> Cordoned and Departed -> Active.
    let departed = client
        .mark_drain_completed(wid, lt)
        .expect("complete drain");
    assert_eq!(
        departed.status,
        WorkerStatus::Departed {
            reason: DepartureReason::DrainCompleted
        }
    );
    let dep_cordon = client
        .mark_cordoned(wid, lt)
        .expect_err("Departed -> Cordoned must fail");
    assert!(matches!(
        dep_cordon,
        MembershipError::Remote {
            code: RpcErrorCode::WorkerDeparted,
            ..
        }
    ));
    let dep_uncordon = client
        .uncordon_worker(wid, lt)
        .expect_err("Departed -> Active must fail");
    assert!(matches!(
        dep_uncordon,
        MembershipError::Remote {
            code: RpcErrorCode::WorkerDeparted,
            ..
        }
    ));

    // 12. Unknown worker returns WorkerNotFound.
    let missing = client
        .mark_cordoned(999_999, LeaseTerm(1))
        .expect_err("unknown worker must fail");
    assert!(matches!(
        missing,
        MembershipError::Remote {
            code: RpcErrorCode::WorkerNotFound,
            ..
        }
    ));

    remote_stream.close();
    cluster.shutdown();
}

#[test]
fn cordoned_status_survives_snapshot_and_restore_round_trip() {
    let hub1 = Arc::new(EventHub::new());
    let mut sm1 = MembershipStateMachine::new(hub1);

    let join_cmd = MembershipCommand::Join {
        negotiated_protocol_version: PROTOCOL_VERSION,
        identity: "snap-cordoned-w1".into(),
        listen_addr: "127.0.0.1:43010".into(),
        tunnel_addr: String::new(),
        probe: sample_probe(false),
        locality: Locality::new("us-west-2", "us-west-2a", "vpc-snap"),
        lease_duration_ms: 30_000,
        fence_margin_ms: 5_000,
        tunnel_key: [7u8; 32],
        telemetry_interval_ms: 5_000,
    };
    sm1.apply(1, LeaderTerm(1), &join_cmd.encode().unwrap());

    let cordon_cmd = MembershipCommand::MarkCordoned {
        worker_id: 1,
        lease_term: LeaseTerm(1),
    };
    sm1.apply(2, LeaderTerm(1), &cordon_cmd.encode().unwrap());

    let rec = sm1.get_worker(1).expect("worker 1 present");
    assert_eq!(rec.status, WorkerStatus::Cordoned);
    assert_eq!(sm1.active_worker_count(), 0);
    assert_eq!(sm1.list_workers(false).len(), 1);
    assert!(sm1.local_drain_remaining(1, Instant::now()).is_none());

    let snap = sm1.encode_snapshot().expect("encode snapshot");

    let hub2 = Arc::new(EventHub::new());
    let mut sm2 = MembershipStateMachine::new(hub2);
    sm2.restore_snapshot(&snap).expect("restore snapshot");

    let restored = sm2.get_worker(1).expect("restored worker 1");
    assert_eq!(restored.status, WorkerStatus::Cordoned);
    assert_eq!(restored.lease_term, LeaseTerm(1));
    assert_eq!(sm2.active_worker_count(), 0);
    assert!(sm2.local_lease_remaining(1, Instant::now()).is_some());
    assert!(sm2.local_drain_remaining(1, Instant::now()).is_none());

    // Uncordon works cleanly on restored state machine.
    let uncordon_cmd = MembershipCommand::UncordonWorker {
        worker_id: 1,
        lease_term: LeaseTerm(1),
    };
    sm2.apply(3, LeaderTerm(1), &uncordon_cmd.encode().unwrap());
    assert_eq!(sm2.get_worker(1).unwrap().status, WorkerStatus::Active);
    assert_eq!(sm2.active_worker_count(), 1);
}

#[test]
fn cordon_wire_messages_and_commands_round_trip() {
    let msgs = [
        MembershipMessage::MarkCordoned {
            worker_id: 7,
            lease_term: LeaseTerm(4),
        },
        MembershipMessage::MarkCordonedReply {
            record: None,
            error: None,
        },
        MembershipMessage::UncordonWorker {
            worker_id: 7,
            lease_term: LeaseTerm(4),
        },
        MembershipMessage::UncordonWorkerReply {
            record: None,
            error: None,
        },
        MembershipMessage::Event(MembershipEvent::WorkerCordoned {
            worker_id: 7,
            lease_term: LeaseTerm(4),
        }),
        MembershipMessage::Event(MembershipEvent::WorkerUncordoned {
            worker_id: 7,
            lease_term: LeaseTerm(4),
        }),
    ];

    for (i, msg) in msgs.iter().enumerate() {
        let frame = msg.encode_frame(i as u64 + 1).expect("encode frame");
        let (hdr, decoded) =
            rvisor_infra_membership::read_membership_frame(&mut &frame[..]).expect("decode frame");
        assert_eq!(hdr.correlation_id, i as u64 + 1);
        assert_eq!(&decoded, msg);
    }

    for cmd in [
        MembershipCommand::MarkCordoned {
            worker_id: 11,
            lease_term: LeaseTerm(3),
        },
        MembershipCommand::UncordonWorker {
            worker_id: 11,
            lease_term: LeaseTerm(3),
        },
    ] {
        let bytes = cmd.encode().expect("encode cmd");
        let decoded = MembershipCommand::decode(&bytes).expect("decode cmd");
        assert_eq!(decoded, cmd);
    }
}
