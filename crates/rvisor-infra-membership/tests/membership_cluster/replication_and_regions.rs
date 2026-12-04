use std::time::Duration;

use rvisor_infra_log::raft::WalDurability;
use rvisor_infra_membership::{
    MembershipClient, MembershipConfig, MembershipError, MembershipEvent, RegionState,
    RegionStatusEvent, RpcErrorCode,
};
use rvisor_protocol::{GpuClass, GpuSlotClass};

use crate::harness::{MembershipCluster, make_join_request};

#[test]
fn region_status_replicates_across_cluster_streams_over_tcp_and_survives_failover_and_snapshot() {
    let mut cluster = MembershipCluster::start_3node(
        "region-status",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("initial leader");
    let leader_id = leader.node_id();
    let follower_id = cluster.follower_id(leader_id);

    let mut client = MembershipClient::connect(cluster.rpc_addr(leader_id)).expect("connect");
    let mut remote_events = MembershipClient::connect(cluster.rpc_addr(leader_id))
        .expect("connect stream")
        .subscribe_events(false)
        .expect("subscribe events");
    let follower_sub = cluster.nodes[&follower_id].subscribe();

    // Initially empty.
    assert!(client.list_region_statuses().unwrap().is_empty());

    // 1. Register us-east-1 as Healthy (epoch 0 -> 1) and verify instant push on both
    //    remote TCP stream and follower local EventHub.
    let r1 = client
        .update_region_status("us-east-1", RegionState::Healthy, Some(0), 1_000, "initial")
        .expect("register healthy");
    assert_eq!(r1.epoch, 1);
    assert_eq!(r1.state, RegionState::Healthy);

    let expected_ev1 = MembershipEvent::RegionStatusChanged(RegionStatusEvent {
        region_id: "us-east-1".into(),
        previous_state: None,
        state: RegionState::Healthy,
        epoch: 1,
        updated_at_unix_ms: 1_000,
        reason: "initial".into(),
    });
    assert_eq!(
        remote_events
            .recv_timeout(Duration::from_secs(2))
            .expect("remote event 1"),
        expected_ev1
    );
    assert_eq!(
        follower_sub
            .recv_timeout(Duration::from_secs(2))
            .expect("follower event 1"),
        expected_ev1
    );

    // 2. Healthy -> Degraded -> Blackout.
    let r2 = client
        .update_region_status("us-east-1", RegionState::Degraded, Some(1), 2_000, "5xx")
        .expect("degraded");
    assert_eq!(r2.epoch, 2);
    let _ = remote_events.recv_timeout(Duration::from_secs(2)).unwrap();
    let _ = follower_sub.recv_timeout(Duration::from_secs(2)).unwrap();

    let r3 = client
        .update_region_status(
            "us-east-1",
            RegionState::Blackout,
            Some(2),
            3_000,
            "blackout",
        )
        .expect("blackout");
    assert_eq!(r3.epoch, 3);
    assert_eq!(
        remote_events
            .recv_timeout(Duration::from_secs(2))
            .expect("remote blackout"),
        MembershipEvent::RegionStatusChanged(RegionStatusEvent {
            region_id: "us-east-1".into(),
            previous_state: Some(RegionState::Degraded),
            state: RegionState::Blackout,
            epoch: 3,
            updated_at_unix_ms: 3_000,
            reason: "blackout".into(),
        })
    );
    let _ = follower_sub.recv_timeout(Duration::from_secs(2)).unwrap();

    // 3. Stale CAS epoch and direct Blackout -> Healthy are both rejected over TCP RPC.
    let stale_err = client
        .update_region_status(
            "us-east-1",
            RegionState::Recovering,
            Some(2),
            3_500,
            "stale",
        )
        .expect_err("stale epoch rejected");
    assert!(matches!(
        stale_err,
        MembershipError::Remote {
            code: RpcErrorCode::RegionEpochConflict,
            ..
        }
    ));

    let bad_transition = client
        .update_region_status(
            "us-east-1",
            RegionState::Healthy,
            Some(3),
            3_600,
            "skip recovering",
        )
        .expect_err("direct blackout->healthy rejected");
    assert!(matches!(
        bad_transition,
        MembershipError::Remote {
            code: RpcErrorCode::InvalidRegionTransition,
            ..
        }
    ));

    // 4. Gated recovery: Blackout -> Recovering -> Healthy, plus second region eu-central-1.
    let r4 = client
        .update_region_status(
            "us-east-1",
            RegionState::Recovering,
            Some(3),
            4_000,
            "probes ok",
        )
        .expect("recovering");
    assert_eq!(r4.epoch, 4);
    let _ = remote_events.recv_timeout(Duration::from_secs(2)).unwrap();
    let _ = follower_sub.recv_timeout(Duration::from_secs(2)).unwrap();

    let r5 = client
        .update_region_status(
            "us-east-1",
            RegionState::Healthy,
            Some(4),
            5_000,
            "recovered",
        )
        .expect("healthy");
    assert_eq!(r5.epoch, 5);
    let _ = remote_events.recv_timeout(Duration::from_secs(2)).unwrap();
    let _ = follower_sub.recv_timeout(Duration::from_secs(2)).unwrap();

    let r_eu = client
        .update_region_status(
            "eu-central-1",
            RegionState::Degraded,
            None,
            5_500,
            "link flap",
        )
        .expect("eu-central-1");
    assert_eq!(r_eu.epoch, 1);
    let _ = remote_events.recv_timeout(Duration::from_secs(2)).unwrap();
    let _ = follower_sub.recv_timeout(Duration::from_secs(2)).unwrap();

    let listed = client.list_region_statuses().expect("list regions");
    assert_eq!(listed, vec![r_eu.clone(), r5.clone()]);
    assert_eq!(
        leader.get_region_status("us-east-1").unwrap(),
        Some(r5.clone())
    );
    assert_eq!(leader.get_region_status("unknown-1").unwrap(), None);

    // 5. Compact/snapshot on leader, kill leader, and verify state survives leader failover.
    leader.compact().expect("compact leader");
    remote_events.close();
    cluster.servers[&leader_id].shutdown();
    cluster.nodes[&leader_id].kill();

    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(5), Some(leader_id))
        .expect("new leader after failover");
    let mut new_client =
        MembershipClient::connect(cluster.rpc_addr(new_leader.node_id())).expect("connect new");
    let after_failover = new_client
        .list_region_statuses()
        .expect("list after failover");
    assert_eq!(after_failover, vec![r_eu.clone(), r5.clone()]);

    // 6. Snapshot on new leader, add a blank learner (node 4), and verify snapshot install
    //    replicates region statuses to the fresh replica.
    new_leader.compact().expect("compact new leader");
    let learner_addr = cluster.spawn_blank_learner(4);
    let add_idx = new_leader
        .add_learner(4, learner_addr)
        .expect("add learner 4");
    new_leader
        .wait_learner_caught_up(4, add_idx, Duration::from_secs(5))
        .expect("learner caught up");
    cluster.wait_all_applied(&[4], add_idx, Duration::from_secs(5));

    let learner = &cluster.nodes[&4];
    assert_eq!(
        learner.list_region_statuses_local().unwrap(),
        vec![r_eu, r5.clone()]
    );
    assert_eq!(
        learner.get_region_status_local("us-east-1").unwrap(),
        Some(r5)
    );
}

#[test]
fn gpu_classes_replicate_across_raft_wire_events_and_snapshots() {
    let mut cluster = MembershipCluster::start_3node(
        "gpu-classes-repl",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let leader_id = leader.node_id();
    let rpc_addr = cluster.rpc_addr(leader_id);

    let sub_client = MembershipClient::connect(rpc_addr).expect("connect sub");
    let mut events = sub_client
        .subscribe_events(false)
        .expect("subscribe events");

    let gpu_classes = vec![
        GpuSlotClass {
            class: GpuClass {
                pci_vendor_id: 0x10de,
                pci_device_id: 0x2330,
                memory_mib: 10_240,
                driver_version: "580.105.08".into(),
                mig_profile: "1g.10gb".into(),
            },
            model: "NVIDIA H100 80GB HBM3".into(),
            count: 7,
        },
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
    ];

    let mut req = make_join_request("gpu-worker-1", 19_100, false, 1);
    req.probe.gpu_count = 5;
    req.probe.gpu_classes = gpu_classes.clone();

    let mut client = MembershipClient::connect(rpc_addr).expect("connect client");
    let joined = client.join(req).expect("gpu worker join");
    assert_eq!(joined.record.probe.gpu_classes, gpu_classes);

    // Subscriber receives WorkerJoined with exact gpu_classes.
    let ev = events.next_event().expect("recv WorkerJoined");
    match ev {
        MembershipEvent::WorkerJoined(rec) => {
            assert_eq!(rec.worker_id, joined.record.worker_id);
            assert_eq!(rec.probe.gpu_classes, gpu_classes);
        }
        other => panic!("expected WorkerJoined, got {other:?}"),
    }

    // ListWorkers over RVMB returns exact gpu_classes.
    let listed = client.list_workers(false).expect("list_workers");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].probe.gpu_classes, gpu_classes);

    // Compact on leader and install snapshot onto a fresh learner (node 4).
    leader.compact().expect("compact leader");
    let learner_addr = cluster.spawn_blank_learner(4);
    let add_idx = leader.add_learner(4, learner_addr).expect("add learner 4");
    leader
        .wait_learner_caught_up(4, add_idx, Duration::from_secs(5))
        .expect("learner caught up");
    cluster.wait_all_applied(&[4], add_idx, Duration::from_secs(5));

    let learner = &cluster.nodes[&4];
    let learner_workers = learner.list_workers_local(false).expect("learner workers");
    assert_eq!(learner_workers.len(), 1);
    assert_eq!(learner_workers[0].probe.gpu_classes, gpu_classes);

    events.close();
}

#[test]
fn tunnel_addr_replicates_over_rvmb_and_invalid_values_are_refused() {
    let cluster = MembershipCluster::start_3node(
        "tunnel_addr_rvmb",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let leader_id = leader.node_id();
    let rpc_addr = cluster.rpc_addr(leader_id);
    let mut client = MembershipClient::connect(rpc_addr).expect("connect to leader");

    // Invalid tunnel_addr values are refused over RVMB with a message naming `tunnel_addr`.
    for bad in [
        "not-a-socket",
        "0.0.0.0:45000",
        "[::]:45000",
        "[::ffff:0.0.0.0]:45000",
        "10.0.0.1:0",
        "[fd00::1]:0",
    ] {
        let mut req = make_join_request("bad-tunnel-worker", 41000, false, 1);
        req.tunnel_addr = bad.into();
        let err = client
            .join(req)
            .expect_err("invalid tunnel_addr must be refused");
        match err {
            MembershipError::Remote {
                code: RpcErrorCode::InvalidRequest,
                message,
                ..
            } => {
                assert!(
                    message.contains("tunnel_addr"),
                    "error for {bad:?} must name tunnel_addr, got {message:?}"
                );
            }
            other => panic!("expected Remote InvalidRequest for {bad:?}, got {other:?}"),
        }
    }

    // Valid tunnel_addr commits, replicates, and is returned by ListWorkers and WorkerJoined events.
    let mut events = MembershipClient::connect(rpc_addr)
        .expect("connect subscriber")
        .subscribe_events(false)
        .expect("subscribe events");
    let mut req = make_join_request("good-tunnel-worker", 41001, false, 2);
    req.tunnel_addr = "10.0.0.9:45000".into();
    let joined = client.join(req).expect("valid tunnel_addr joins");
    assert_eq!(joined.record.tunnel_addr, "10.0.0.9:45000");

    let ev = events.next_event().expect("recv WorkerJoined");
    match ev {
        MembershipEvent::WorkerJoined(rec) => {
            assert_eq!(rec.worker_id, joined.record.worker_id);
            assert_eq!(rec.tunnel_addr, "10.0.0.9:45000");
        }
        other => panic!("expected WorkerJoined, got {other:?}"),
    }

    cluster.wait_all_applied(&[1, 2, 3], joined.raft_index, Duration::from_secs(5));
    for nid in [1u64, 2, 3] {
        let workers = cluster.nodes[&nid]
            .list_workers_local(false)
            .expect("list_workers_local");
        assert_eq!(workers.len(), 1);
        assert_eq!(workers[0].worker_id, joined.record.worker_id);
        assert_eq!(workers[0].tunnel_addr, "10.0.0.9:45000");
    }

    let listed = client.list_workers(false).expect("list_workers");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].tunnel_addr, "10.0.0.9:45000");

    events.close();
}
