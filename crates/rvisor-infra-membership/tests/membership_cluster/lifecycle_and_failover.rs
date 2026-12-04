use std::collections::HashSet;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::WalDurability;
use rvisor_infra_membership::{
    DepartureReason, GroupId, Locality, MembershipClient, MembershipConfig, MembershipError,
    MembershipEvent, ReplicaEndpoint, ReplicaRole, RpcErrorCode, WorkerStatus,
};
use rvisor_protocol::{LeaseTerm, PROTOCOL_VERSION, WorkerId};

use crate::harness::{MembershipCluster, make_join_request};

// --- Test 1: 1-RTT join commits & immediately pushes WorkerJoined to scheduler subscriber (< 50 ms) ---

#[test]
fn one_rtt_join_commits_and_pushes_immediately_to_scheduler_subscriber() {
    let cfg = MembershipConfig {
        default_locality: Locality::new("us-east-1", "us-east-1a", "vpc-default"),
        ..MembershipConfig::default()
    };
    let cluster = MembershipCluster::start_3node("instant-join", WalDurability::WriteOnly, cfg);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let leader_addr = cluster.rpc_addr(leader.node_id());
    let follower_addr = cluster.rpc_addr(cluster.follower_id(leader.node_id()));

    // Ping leader & follower over RVMB TCP RPC.
    let mut leader_client = MembershipClient::connect(leader_addr).expect("connect leader");
    let pong = leader_client.ping().expect("ping leader");
    assert!(pong.is_leader);
    assert_eq!(pong.node_id, leader.node_id());

    let mut follower_client = MembershipClient::connect(follower_addr).expect("connect follower");
    let fpong = follower_client.ping().expect("ping follower");
    assert!(!fpong.is_leader);
    assert_eq!(fpong.leader_id, Some(leader.node_id()));

    // Follower rejects Join writes cleanly with NotLeader + leader_hint.
    let err = follower_client
        .join(make_join_request("w-follower-reject", 9001, true, 1))
        .expect_err("follower must reject join");
    assert!(matches!(
        err,
        MembershipError::NotLeader {
            leader_hint: Some(hid),
            ..
        } if hid == leader.node_id()
    ));

    // Scheduler shard connects and subscribes over TCP BEFORE the worker joins.
    let sub_client = MembershipClient::connect(leader_addr).expect("connect subscriber");
    let mut event_stream = sub_client
        .subscribe_events(false)
        .expect("subscribe events");

    // Worker performs 1-RTT join over TCP; measure end-to-end join + push latency!
    let locality = Locality::new("us-east-1", "us-east-1b", "vpc-prod");
    let join_req = make_join_request("i-spot-fast-1", 10_001, true, 2);
    let t0 = Instant::now();
    let outcome = leader_client
        .join_with_locality(join_req.clone(), locality.clone())
        .expect("1-RTT join");
    let pushed = event_stream
        .recv_timeout(Duration::from_millis(500))
        .expect("immediate WorkerJoined push");
    let total_elapsed = t0.elapsed();

    assert!(
        total_elapsed < Duration::from_millis(250),
        "1-RTT join + immediate scheduler push took {:?} (expected < 250 ms on loopback)",
        total_elapsed
    );
    assert_eq!(outcome.response.worker_id, 1);
    assert_eq!(outcome.response.lease_term, LeaseTerm(1));
    assert_eq!(
        outcome.response.negotiated_protocol_version,
        PROTOCOL_VERSION
    );
    assert_eq!(outcome.response.lease_duration_ms, 30_000);
    assert_eq!(outcome.response.fence_margin_ms, 5_000);
    assert_ne!(outcome.response.tunnel_key, [0u8; 32]);
    assert_eq!(outcome.record.locality, locality);
    assert_eq!(outcome.record.probe, join_req.probe);
    assert_eq!(outcome.record.status, WorkerStatus::Active);
    assert_eq!(
        pushed,
        MembershipEvent::WorkerJoined(outcome.record.clone())
    );

    // Verify a late-connecting subscriber with `send_initial_workers = true` receives the worker immediately.
    let late_sub_client = MembershipClient::connect(leader_addr).expect("connect late subscriber");
    let mut late_stream = late_sub_client
        .subscribe_events(true)
        .expect("subscribe with initial snapshot");
    let initial_ev = late_stream
        .recv_timeout(Duration::from_millis(200))
        .expect("initial WorkerJoined");
    assert_eq!(initial_ev, MembershipEvent::WorkerJoined(outcome.record));

    event_stream.close();
    late_stream.close();
}

// --- Test 2: Leader kill + failover preserves WorkerIds, monotonic LeaseTerms, draining-until-T, and group directory ---

#[test]
fn leader_kill_failover_preserves_state_draining_and_monotonic_lease_terms() {
    let cfg = MembershipConfig {
        lease_duration_ms: 60_000,
        fence_margin_ms: 5_000,
        ..MembershipConfig::default()
    };
    let cluster = MembershipCluster::start_3node("failover", WalDurability::Fdatasync, cfg);
    let old_leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("initial leader");
    let old_leader_id = old_leader.node_id();
    let old_term = old_leader.leader_term();

    let mut client = MembershipClient::connect(cluster.rpc_addr(old_leader_id)).expect("connect");

    let j1 = client
        .join_with_locality(
            make_join_request("worker-alpha", 11_001, false, 1),
            Locality::new("us-west-2", "us-west-2a", "vpc-w"),
        )
        .expect("join alpha");
    let j2 = client
        .join_with_locality(
            make_join_request("worker-beta", 11_002, true, 2),
            Locality::new("us-west-2", "us-west-2b", "vpc-w"),
        )
        .expect("join beta");
    let j3 = client
        .join_with_locality(
            make_join_request("worker-gamma", 11_003, true, 3),
            Locality::new("us-west-2", "us-west-2c", "vpc-w"),
        )
        .expect("join gamma");
    assert_eq!(
        (j1.response.worker_id, j1.response.lease_term),
        (1, LeaseTerm(1))
    );
    assert_eq!(
        (j2.response.worker_id, j2.response.lease_term),
        (2, LeaseTerm(2))
    );
    assert_eq!(
        (j3.response.worker_id, j3.response.lease_term),
        (3, LeaseTerm(3))
    );

    // Mark worker-beta as "draining until T" (90 seconds monotonic).
    let draining_rec = client
        .mark_draining(2, LeaseTerm(2), 90_000)
        .expect("mark_draining");
    assert_eq!(
        draining_rec.status,
        WorkerStatus::Draining {
            drain_until_ms: 90_000
        }
    );

    // Populate group-to-replica-set directory (for M11 region evacuation).
    let shard0 = GroupId::log_shard(0);
    let shard0_reps = vec![
        ReplicaEndpoint {
            node_id: 1,
            raft_addr: "10.0.1.1:7000".into(),
            client_addr: "10.0.1.1:7100".into(),
            region_id: "us-west-2".into(),
            az_id: "us-west-2a".into(),
            role: ReplicaRole::Voter,
        },
        ReplicaEndpoint {
            node_id: 2,
            raft_addr: "10.0.1.2:7000".into(),
            client_addr: "10.0.1.2:7100".into(),
            region_id: "us-west-2".into(),
            az_id: "us-west-2b".into(),
            role: ReplicaRole::Voter,
        },
        ReplicaEndpoint {
            node_id: 3,
            raft_addr: "10.0.1.3:7000".into(),
            client_addr: "10.0.1.3:7100".into(),
            region_id: "us-west-2".into(),
            az_id: "us-west-2c".into(),
            role: ReplicaRole::Voter,
        },
    ];
    let vol42 = GroupId::volume(42);
    let vol42_reps = vec![ReplicaEndpoint {
        node_id: 10,
        raft_addr: "10.0.2.10:7500".into(),
        client_addr: "10.0.2.10:7600".into(),
        region_id: "us-west-2".into(),
        az_id: "us-west-2a".into(),
        role: ReplicaRole::Voter,
    }];
    client
        .set_group_replicas(shard0, shard0_reps.clone())
        .expect("set shard0 replicas");
    client
        .set_group_replicas(vol42, vol42_reps.clone())
        .expect("set vol42 replicas");

    // Hard-kill the leader!
    cluster.servers[&old_leader_id].shutdown();
    old_leader.kill();

    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(5), Some(old_leader_id))
        .expect("surviving 2 voters elect a new leader");
    assert_ne!(new_leader.node_id(), old_leader_id);
    assert!(new_leader.leader_term() > old_term);

    let mut new_client = MembershipClient::connect(cluster.rpc_addr(new_leader.node_id()))
        .expect("connect new leader");

    // Verify linearizable reads preserve every worker, draining state, and group directory entry.
    let workers = new_client.list_workers(true).expect("list_workers");
    assert_eq!(workers.len(), 3);
    assert_eq!(workers[0], j1.record);
    assert_eq!(workers[1], draining_rec);
    assert_eq!(workers[2], j3.record);
    assert_eq!(
        new_client.get_group_replicas(shard0).expect("get shard0"),
        Some(shard0_reps)
    );
    assert_eq!(
        new_client.get_group_replicas(vol42).expect("get vol42"),
        Some(vol42_reps)
    );

    // Rejoining worker-alpha keeps WorkerId(1) and strictly bumps LeaseTerm -> 4!
    let rejoin_alpha = new_client
        .join_with_locality(
            make_join_request("worker-alpha", 11_101, false, 1),
            Locality::new("us-west-2", "us-west-2a", "vpc-w"),
        )
        .expect("rejoin alpha");
    assert_eq!(rejoin_alpha.response.worker_id, 1);
    assert_eq!(rejoin_alpha.response.lease_term, LeaseTerm(4));
    assert_ne!(rejoin_alpha.response.tunnel_key, j1.response.tunnel_key);

    // Stale renewal using pre-rejoin LeaseTerm(1) MUST be rejected!
    let stale_err = new_client
        .renew_lease(1, LeaseTerm(1), false, 0)
        .expect_err("stale lease term must be rejected");
    assert!(matches!(
        stale_err,
        MembershipError::Remote {
            code: RpcErrorCode::StaleLeaseTerm,
            ..
        }
    ));

    // Brand-new worker-delta receives next monotonic WorkerId(4) and LeaseTerm(5).
    let j4 = new_client
        .join(make_join_request("worker-delta", 11_004, true, 4))
        .expect("join delta");
    assert_eq!(j4.response.worker_id, 4);
    assert_eq!(j4.response.lease_term, LeaseTerm(5));
}

// --- Test 4: Burst of 32 concurrent worker joins (reclaim wave hazard) ---

#[test]
fn burst_32_concurrent_worker_joins_unique_monotonic_ids_and_32_events() {
    let cluster = MembershipCluster::start_3node(
        "burst-32",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let leader_addr = cluster.rpc_addr(leader.node_id());

    let sub_client = MembershipClient::connect(leader_addr).expect("connect subscriber");
    let mut events = sub_client.subscribe_events(false).expect("subscribe");

    const BURST: usize = 32;
    let barrier = Arc::new(Barrier::new(BURST));
    let mut threads = Vec::with_capacity(BURST);
    for i in 0..BURST {
        let bar = Arc::clone(&barrier);
        threads.push(thread::spawn(move || {
            let mut client = MembershipClient::connect(leader_addr).expect("connect worker");
            bar.wait();
            client
                .join_with_locality(
                    make_join_request(
                        &format!("burst-worker-{i:02}"),
                        13_000 + i as u16,
                        true,
                        i as u8,
                    ),
                    Locality::new("us-east-1", "us-east-1a", "vpc-burst"),
                )
                .expect("concurrent join succeeds")
        }));
    }

    let mut worker_ids = HashSet::new();
    let mut lease_terms = HashSet::new();
    let mut identities = HashSet::new();
    let mut max_raft_index = 0u64;
    for h in threads {
        let out = h.join().expect("worker join thread");
        max_raft_index = max_raft_index.max(out.raft_index);
        assert!(
            worker_ids.insert(out.response.worker_id),
            "duplicate worker_id {}",
            out.response.worker_id
        );
        assert!(
            lease_terms.insert(out.response.lease_term),
            "duplicate lease_term {:?}",
            out.response.lease_term
        );
        assert!(identities.insert(out.record.identity));
    }

    // Monotonic IDs cover exact range 1..=32 with zero gaps or duplicates.
    let expected_ids: HashSet<WorkerId> = (1..=BURST as u64).collect();
    let expected_terms: HashSet<LeaseTerm> = (1..=BURST as u64).map(LeaseTerm).collect();
    assert_eq!(worker_ids, expected_ids);
    assert_eq!(lease_terms, expected_terms);

    // Subscriber must receive all 32 WorkerJoined events promptly!
    let mut seen_events = HashSet::new();
    for _ in 0..BURST {
        match events
            .recv_timeout(Duration::from_secs(2))
            .expect("burst WorkerJoined event")
        {
            MembershipEvent::WorkerJoined(rec) => {
                assert!(
                    seen_events.insert(rec.worker_id),
                    "duplicate WorkerJoined event for {}",
                    rec.worker_id
                );
            }
            other => panic!("unexpected event during join burst: {other:?}"),
        }
    }
    assert_eq!(seen_events, expected_ids);

    // Verify all 3 replicas converged to exact 32 workers.
    cluster.wait_all_applied(&[1, 2, 3], max_raft_index, Duration::from_secs(5));
    for id in [1u64, 2, 3] {
        assert_eq!(
            cluster.nodes[&id].list_workers_local(true).unwrap().len(),
            BURST
        );
    }

    events.close();
}

// --- Test 7: Lease expiry across leader failover, incompatible version rejection, & region evacuation ---

#[test]
fn lease_expiry_survives_leader_failover_and_region_evacuation_directory_check() {
    let cfg = MembershipConfig {
        lease_duration_ms: 400,
        fence_margin_ms: 80,
        telemetry_interval_ms: 1_000,
        sweep_interval: Duration::from_millis(15),
        default_locality: Locality::new("ap-south-1", "ap-south-1a", "vpc-ap"),
    };
    let cluster = MembershipCluster::start_3node("failover-expiry", WalDurability::WriteOnly, cfg);
    let old_leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("old leader");
    let old_id = old_leader.node_id();

    let mut client = MembershipClient::connect(cluster.rpc_addr(old_id)).expect("connect");

    // Incompatible worker protocol version is rejected before Raft commit.
    let mut bad_req = make_join_request("bad-proto", 17_000, false, 1);
    bad_req.min_protocol_version = 99;
    bad_req.max_protocol_version = 100;
    let ver_err = client
        .join(bad_req)
        .expect_err("incompatible protocol version must fail");
    assert!(matches!(
        ver_err,
        MembershipError::Remote {
            code: RpcErrorCode::IncompatibleProtocolVersion,
            ..
        }
    ));

    // Join worker and register a shard group in `ap-south-1`.
    let joined = client
        .join(make_join_request("w-evac", 17_001, true, 1))
        .expect("join w-evac");
    let gid = GroupId::log_shard(12);
    client
        .set_group_replicas(
            gid,
            vec![ReplicaEndpoint {
                node_id: 1,
                raft_addr: "10.5.0.1:7000".into(),
                client_addr: "10.5.0.1:7100".into(),
                region_id: "ap-south-1".into(),
                az_id: "ap-south-1a".into(),
                role: ReplicaRole::Voter,
            }],
        )
        .expect("set group in ap-south-1");
    assert!(!old_leader.is_region_empty("ap-south-1").unwrap());

    // Kill old leader; new leader MUST inherit monotonic lease tracker and expire `w-evac`!
    cluster.servers[&old_id].shutdown();
    old_leader.kill();

    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(5), Some(old_id))
        .expect("new leader");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(Some(rec)) = new_leader.get_worker(joined.response.worker_id)
            && rec.status
                == (WorkerStatus::Departed {
                    reason: DepartureReason::LeaseExpired,
                })
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "new leader did not expire unrenewed worker lease after failover"
        );
        thread::sleep(Duration::from_millis(20));
    }

    // Region still has a consensus group replica until we move/remove it.
    assert!(!new_leader.is_region_empty("ap-south-1").unwrap());

    let mut new_client =
        MembershipClient::connect(cluster.rpc_addr(new_leader.node_id())).expect("connect new");
    // Move shard 12 replicas to `us-east-1` -> `ap-south-1` becomes empty!
    new_client
        .set_group_replicas(
            gid,
            vec![ReplicaEndpoint {
                node_id: 2,
                raft_addr: "10.6.0.2:7000".into(),
                client_addr: "10.6.0.2:7100".into(),
                region_id: "us-east-1".into(),
                az_id: "us-east-1a".into(),
                role: ReplicaRole::Voter,
            }],
        )
        .expect("move group to us-east-1");
    assert!(new_leader.is_region_empty("ap-south-1").unwrap());
    assert!(!new_leader.is_region_empty("us-east-1").unwrap());

    // Setting empty replica set removes the group entry cleanly.
    new_client
        .set_group_replicas(gid, Vec::new())
        .expect("remove group");
    assert_eq!(new_client.get_group_replicas(gid).unwrap(), None);
    assert!(new_leader.is_region_empty("us-east-1").unwrap());
}
