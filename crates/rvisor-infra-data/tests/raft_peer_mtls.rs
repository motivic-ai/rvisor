#![forbid(unsafe_code)]

//! End-to-end peer mTLS 1.3 integration tests for `rvisor-infra-data`
//! wired onto `rvisor-infra-log::raft`'s `RaftPeerMtlsConfig` hooks via
//! [`DataRaftPeerMtlsConfig`].
//!
//! Covers:
//! - Full 3-node mTLS 1.3 cluster (both Raft peer transport and `RVDT` client listeners):
//!   `Dict`, `Ring`, `Queue`, `Counter`, `Lock`, linearizable sound-lease `DictGet`,
//!   log compaction + `InstallSnapshot` catch-up, and planned `transfer_leadership`.
//! - Fail-closed security matrix: plaintext peer, untrusted foreign CA, wrong region,
//!   wrong role (`Worker`, `Edge`), wrong shard (`SvidRole::log(region, "0", ...)`),
//!   and plaintext `BoundRaftNode` + `RaftConfig::with_peer_mtls` mismatch.
//! - Zero-downtime Loop 2 leaf SVID rotation via `DataRaftPeerMtlsConfig::rotate_leaf`
//!   under live load, follower restart with fresh TLS 1.3 handshakes, and leadership transfer.

#[allow(dead_code)]
#[path = "support/raft_peer_mtls.rs"]
mod harness;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use harness::{
    ClusterMode, DataRaftCluster, REGION, TRUST_DOMAIN, issue_resolver, new_authority,
    probe_presented_leaf_der,
};
use rvisor_infra_data::{
    CreateOrOpenReq, DEFAULT_DATA_SVID_SHARD, DataRaftPeerMtlsConfig, DataRaftStateMachine,
    LockMode, ObjectKind,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, RaftConfig, RaftError, RaftNode, RaftPeerMtlsConfig, RaftRpc,
    ReplicatedLog, TcpTransport, WalDurability,
};
use rvisor_infra_svid::{
    MtlsTcpAcceptor, MtlsTcpConnector, PeerPolicy, SvidRole, TwoLoopAuthority,
    build_mtls_client_config, build_mtls_server_config,
};
use rvisor_protocol::LeaderTerm;

// ============================================================================
// 1. 3-node full mTLS 1.3 end-to-end: primitives, sound lease, compaction,
//    InstallSnapshot catch-up, and planned leadership transfer
// ============================================================================

#[test]
fn data_raft_3node_full_mtls_e2e_primitives_compaction_snapshot_and_failover() {
    let mut cluster = DataRaftCluster::start(
        "e2e-full-mtls",
        ClusterMode::FullMtls,
        WalDurability::WriteOnly,
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(15), None)
        .expect("leader elected");
    let mut client = cluster.connect(leader_id);

    // 1. Dict + linearizable sound-lease DictGet
    let dict = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "mtls-e2e", "d1"))
        .expect("create dict");
    client
        .dict_put(dict.object_id, &[("k1", "v1"), ("k2", "v2")], false)
        .expect("dict_put");
    assert!(
        cluster.replicas[&leader_id].raft.has_lease(),
        "leader should hold sound read lease after quorum commit"
    );
    let got = client
        .dict_get(dict.object_id, &["k1", "k2", "missing"], false)
        .expect("linearizable dict_get");
    assert_eq!(
        got[0].as_ref().map(|v| v.value.as_slice()),
        Some(b"v1".as_slice())
    );
    assert_eq!(
        got[1].as_ref().map(|v| v.value.as_slice()),
        Some(b"v2".as_slice())
    );
    assert!(got[2].is_none());

    // 2. Ring
    let ring = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "mtls-e2e", "r1"))
        .expect("create ring");
    let app = client
        .ring_append_batch(ring.object_id, &["msg-0", "msg-1"], false)
        .expect("ring_append_batch");
    assert_eq!(app.first_seq, 0);
    assert_eq!(app.last_seq, 1);
    let fetched = client
        .ring_fetch(ring.object_id, "reader-1", 0, 10, 64 * 1024, 0)
        .expect("ring_fetch");
    assert_eq!(fetched.items.len(), 2);
    assert_eq!(fetched.items[0].payload, b"msg-0");
    assert_eq!(fetched.items[1].payload, b"msg-1");

    // 3. Queue
    let queue = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "mtls-e2e", "q1"))
        .expect("create queue");
    client
        .queue_put_batch(queue.object_id, &["job-a", "job-b"], false)
        .expect("queue_put_batch");
    let deliveries = client
        .queue_get(queue.object_id, "worker-1", 2, 5_000, 0, false)
        .expect("queue_get");
    assert_eq!(deliveries.len(), 2);
    assert_eq!(deliveries[0].payload, b"job-a");
    assert_eq!(deliveries[1].payload, b"job-b");
    let acked = client
        .queue_ack(queue.object_id, &[deliveries[0].delivery_id], false)
        .expect("queue_ack");
    assert_eq!(acked, 1);
    let qstats = client.queue_stats(queue.object_id).expect("queue_stats");
    assert_eq!(qstats.in_flight, 1);

    // 4. Counter
    let counter = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "mtls-e2e",
            "c1",
        ))
        .expect("create counter");
    assert_eq!(
        client
            .counter_add(counter.object_id, 17, false)
            .expect("counter_add"),
        17
    );
    assert_eq!(
        client
            .counter_get(counter.object_id, false)
            .expect("counter_get"),
        17
    );

    // 5. Lock
    let lock = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "mtls-e2e", "l1"))
        .expect("create lock");
    let acq = client
        .lock_acquire(lock.object_id, "holder-1", LockMode::Exclusive, 10_000, 0)
        .expect("lock_acquire");
    assert!(acq.fencing_token > 0);
    assert_eq!(
        client
            .lock_release(lock.object_id, "holder-1", acq.fencing_token)
            .expect("lock_release"),
        0
    );

    // 6. Log compaction + lagging/restarted follower InstallSnapshot catch-up over mTLS
    let follower_id = [1, 2, 3]
        .into_iter()
        .find(|&id| id != leader_id)
        .expect("follower id");
    cluster.kill_node(follower_id);

    for i in 0..20u32 {
        let k = format!("snap-k-{i:02}");
        let v = format!("snap-v-{i:02}");
        client
            .dict_put(dict.object_id, &[(k.as_str(), v.as_str())], false)
            .expect("dict_put before compaction");
    }
    let compact_idx = cluster.replicas[&leader_id].raft.applied_index();
    cluster.replicas[&leader_id]
        .raft
        .compact_up_to(compact_idx)
        .expect("compact_up_to on leader");
    assert!(
        cluster.replicas[&leader_id].raft.snapshot_index() >= compact_idx,
        "leader snapshot_index must advance to >= {compact_idx}"
    );

    // Write tail entries after compaction.
    for i in 0..3u32 {
        let k = format!("tail-k-{i}");
        let v = format!("tail-v-{i}");
        client
            .dict_put(dict.object_id, &[(k.as_str(), v.as_str())], false)
            .expect("dict_put tail after compaction");
    }
    let tail_idx = cluster.replicas[&leader_id].raft.applied_index();

    // Restart the follower with wiped state so it MUST catch up via InstallSnapshot over mTLS.
    cluster.restart_node(follower_id, true);
    cluster.wait_all_applied(tail_idx, Duration::from_secs(20));

    // 7. Planned leadership transfer to the caught-up follower + post-transfer reads & writes
    drop(client);
    cluster.replicas[&leader_id]
        .raft
        .transfer_leadership(Some(follower_id), Duration::from_secs(15))
        .expect("transfer_leadership over mTLS");

    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(15), Some(leader_id))
        .expect("new leader elected after transfer");
    assert_eq!(
        new_leader, follower_id,
        "planned transfer should promote the targeted follower"
    );

    let mut new_client = cluster.connect(new_leader);
    let post_got = new_client
        .dict_get(dict.object_id, &["k1", "snap-k-19", "tail-k-2"], false)
        .expect("dict_get on new leader");
    assert_eq!(
        post_got[0].as_ref().map(|v| v.value.as_slice()),
        Some(b"v1".as_slice())
    );
    assert_eq!(
        post_got[1].as_ref().map(|v| v.value.as_slice()),
        Some(b"snap-v-19".as_slice())
    );
    assert_eq!(
        post_got[2].as_ref().map(|v| v.value.as_slice()),
        Some(b"tail-v-2".as_slice())
    );
    assert_eq!(
        new_client
            .counter_get(counter.object_id, false)
            .expect("counter_get on new leader"),
        17
    );

    new_client
        .dict_put(dict.object_id, &[("post-failover", "ok-over-mtls")], false)
        .expect("post-failover write");
    let verified = new_client
        .dict_get(dict.object_id, &["post-failover"], false)
        .expect("post-failover read");
    assert_eq!(
        verified[0].as_ref().map(|v| v.value.as_slice()),
        Some(b"ok-over-mtls".as_slice())
    );
}

// ============================================================================
// 2. Fail-closed security matrix
// ============================================================================

fn build_permissive_peer_mtls(
    authority: &TwoLoopAuthority,
    role: &SvidRole,
    trust_bundle_override: Option<rvisor_infra_svid::TrustBundleStore>,
) -> RaftPeerMtlsConfig {
    let resolver = issue_resolver(authority, role);
    let bundle = trust_bundle_override.unwrap_or_else(|| authority.trust_bundle_store());
    let server_cfg = build_mtls_server_config(
        Arc::clone(&resolver),
        bundle.clone(),
        PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
    )
    .expect("permissive server cfg");
    let client_cfg = build_mtls_client_config(
        resolver,
        bundle,
        PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
    )
    .expect("permissive client cfg");
    RaftPeerMtlsConfig::new(
        MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(Duration::from_secs(2)),
        MtlsTcpConnector::new(client_cfg)
            .with_connect_timeout(Duration::from_secs(2))
            .with_handshake_timeout(Duration::from_secs(2)),
        rvisor_infra_data::DEFAULT_TLS_SERVER_NAME,
    )
}

#[test]
fn data_raft_peer_mtls_fail_closed_security_matrix() {
    let auth_main = new_authority(TRUST_DOMAIN);
    let auth_foreign = new_authority(TRUST_DOMAIN);

    let data_node1_role = SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, "node-1");
    let data_node2_role = SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, "node-2");

    let node1_mtls = DataRaftPeerMtlsConfig::new(
        TRUST_DOMAIN,
        REGION,
        issue_resolver(&auth_main, &data_node1_role),
        auth_main.trust_bundle_store(),
    )
    .with_handshake_timeout(Duration::from_secs(2))
    .build()
    .expect("node1 DataRaftPeerMtlsConfig");

    let node2_mtls = DataRaftPeerMtlsConfig::new(
        TRUST_DOMAIN,
        REGION,
        issue_resolver(&auth_main, &data_node2_role),
        auth_main.trust_bundle_store(),
    )
    .with_handshake_timeout(Duration::from_secs(2))
    .build()
    .expect("node2 DataRaftPeerMtlsConfig");

    let (srv_tx, srv_rx) = mpsc::channel::<RaftRpc>();
    let mut server = TcpTransport::bind_with_mtls(
        "127.0.0.1:0".parse().unwrap(),
        node1_mtls.clone(),
        move |rpc| srv_tx.send(rpc).is_ok(),
    )
    .expect("bind mTLS data Raft transport");
    let server_addr = server.local_addr();

    let vote_rpc = RaftRpc::RequestVote {
        term: LeaderTerm(1),
        candidate_id: 99,
        last_log_index: 0,
        last_log_term: LeaderTerm(0),
        force: false,
    };
    let vote_frame = vote_rpc.encode_frame().expect("encode vote frame");

    // 1. Plaintext TcpTransport peer talking to mTLS data Raft node.
    let mut plain_peer =
        TcpTransport::bind("127.0.0.1:0".parse().unwrap(), |_| true).expect("bind plain peer");
    plain_peer.register_peer(1, server_addr);
    plain_peer.send_frame(1, vote_frame.clone());
    assert!(
        srv_rx.recv_timeout(Duration::from_millis(250)).is_err(),
        "plaintext peer must be rejected by mTLS data Raft node"
    );
    plain_peer.shutdown();

    // 2. Foreign / untrusted CA SVID peer (even with valid data role).
    let foreign_mtls = build_permissive_peer_mtls(
        &auth_foreign,
        &SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, "foreign-node"),
        Some(auth_main.trust_bundle_store()),
    );
    let mut foreign_peer =
        TcpTransport::bind_with_mtls("127.0.0.1:0".parse().unwrap(), foreign_mtls, |_| true)
            .expect("bind foreign CA peer");
    foreign_peer.register_peer(1, server_addr);
    foreign_peer.send_frame(1, vote_frame.clone());
    assert!(
        srv_rx.recv_timeout(Duration::from_millis(250)).is_err(),
        "foreign CA peer must be rejected at TLS handshake"
    );
    foreign_peer.shutdown();

    // 3. Wrong region (`eu-west`) peer.
    let wrong_region_mtls = build_permissive_peer_mtls(
        &auth_main,
        &SvidRole::log("eu-west", DEFAULT_DATA_SVID_SHARD, "node-eu"),
        None,
    );
    let mut wrong_region_peer =
        TcpTransport::bind_with_mtls("127.0.0.1:0".parse().unwrap(), wrong_region_mtls, |_| true)
            .expect("bind wrong-region peer");
    wrong_region_peer.register_peer(1, server_addr);
    wrong_region_peer.send_frame(1, vote_frame.clone());
    assert!(
        srv_rx.recv_timeout(Duration::from_millis(250)).is_err(),
        "wrong region peer must be rejected"
    );
    wrong_region_peer.shutdown();

    // 4a. Wrong role: Worker (`SvidRole::worker("us-west", "w-bad")`).
    let worker_mtls =
        build_permissive_peer_mtls(&auth_main, &SvidRole::worker(REGION, "w-bad"), None);
    let mut worker_peer =
        TcpTransport::bind_with_mtls("127.0.0.1:0".parse().unwrap(), worker_mtls, |_| true)
            .expect("bind worker peer");
    worker_peer.register_peer(1, server_addr);
    worker_peer.send_frame(1, vote_frame.clone());
    assert!(
        srv_rx.recv_timeout(Duration::from_millis(250)).is_err(),
        "worker role peer must be rejected"
    );
    worker_peer.shutdown();

    // 4b. Wrong role: Edge (`SvidRole::edge("us-west", "e-bad")`).
    let edge_mtls = build_permissive_peer_mtls(&auth_main, &SvidRole::edge(REGION, "e-bad"), None);
    let mut edge_peer =
        TcpTransport::bind_with_mtls("127.0.0.1:0".parse().unwrap(), edge_mtls, |_| true)
            .expect("bind edge peer");
    edge_peer.register_peer(1, server_addr);
    edge_peer.send_frame(1, vote_frame.clone());
    assert!(
        srv_rx.recv_timeout(Duration::from_millis(250)).is_err(),
        "edge role peer must be rejected"
    );
    edge_peer.shutdown();

    // 5a. Wrong shard (`SvidRole::log("us-west", "0", "log-node-4")`) — inbound rejection.
    let wrong_shard_mtls =
        build_permissive_peer_mtls(&auth_main, &SvidRole::log(REGION, "0", "log-node-4"), None);
    let mut wrong_shard_peer = TcpTransport::bind_with_mtls(
        "127.0.0.1:0".parse().unwrap(),
        wrong_shard_mtls.clone(),
        |_| true,
    )
    .expect("bind wrong-shard peer");
    wrong_shard_peer.register_peer(1, server_addr);
    wrong_shard_peer.send_frame(1, vote_frame.clone());
    assert!(
        srv_rx.recv_timeout(Duration::from_millis(250)).is_err(),
        "non-data log shard ('0') must be rejected inbound by data Raft peer_verifier"
    );
    wrong_shard_peer.shutdown();

    // 5b. Wrong shard — outbound rejection (data node must refuse to send frames to shard "0").
    let (ws_tx, ws_rx) = mpsc::channel::<RaftRpc>();
    let mut wrong_shard_server = TcpTransport::bind_with_mtls(
        "127.0.0.1:0".parse().unwrap(),
        wrong_shard_mtls,
        move |rpc| ws_tx.send(rpc).is_ok(),
    )
    .expect("bind wrong-shard server");
    let mut authorized_peer =
        TcpTransport::bind_with_mtls("127.0.0.1:0".parse().unwrap(), node2_mtls, |_| true)
            .expect("bind authorized data peer");
    authorized_peer.register_peer(9, wrong_shard_server.local_addr());
    authorized_peer.send_frame(9, vote_frame.clone());
    assert!(
        ws_rx.recv_timeout(Duration::from_millis(250)).is_err(),
        "data Raft node must reject non-data log shard ('0') outbound before sending frames"
    );

    // Sanity check: authorized data shard peer succeeds immediately!
    authorized_peer.register_peer(1, server_addr);
    authorized_peer.send_frame(1, vote_frame);
    let got = srv_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("authorized data Raft peer must succeed");
    assert_eq!(got, vote_rpc);

    authorized_peer.shutdown();
    wrong_shard_server.shutdown();
    server.shutdown();

    // 6. Mismatched plaintext BoundRaftNode paired with RaftConfig::with_peer_mtls fails closed.
    let plain_bound = BoundRaftNode::<DataRaftStateMachine>::bind_ephemeral().expect("bind plain");
    assert!(!plain_bound.is_mtls());
    let cluster = ClusterConfig::voters_only(vec![(1, plain_bound.addr)]);
    let cfg = RaftConfig::new(1, cluster, WalDurability::InMemory, None).with_peer_mtls(node1_mtls);
    let err = match RaftNode::spawn(cfg, DataRaftStateMachine::new(REGION, 1), Some(plain_bound)) {
        Ok(node) => {
            node.shutdown();
            panic!("expected RaftError::InvalidConfig for plaintext BoundRaftNode + peer_mtls");
        }
        Err(e) => e,
    };
    assert!(
        matches!(err, RaftError::InvalidConfig(_)),
        "expected RaftError::InvalidConfig, got {err:?}"
    );
}

// ============================================================================
// 3. Zero-downtime Loop 2 leaf SVID rotation under load + restart + transfer
// ============================================================================

#[test]
fn data_raft_peer_mtls_zero_downtime_leaf_svid_rotation_under_load() {
    let mut cluster = DataRaftCluster::start(
        "leaf-rotation",
        ClusterMode::FullMtls,
        WalDurability::WriteOnly,
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(15), None)
        .expect("leader elected");
    let follower_id = [1, 2, 3]
        .into_iter()
        .find(|&id| id != leader_id)
        .expect("follower id");

    let mut setup_client = cluster.connect(leader_id);
    let dict = setup_client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "mtls-rot",
            "rot-dict",
        ))
        .expect("create dict");
    setup_client
        .dict_put(dict.object_id, &[("init", "before-rot")], false)
        .expect("initial put");
    drop(setup_client);

    let stop_load = Arc::new(AtomicBool::new(false));
    let committed_ops = Arc::new(AtomicU64::new(0));
    let load_stop = Arc::clone(&stop_load);
    let load_ops = Arc::clone(&committed_ops);
    let mut load_client = cluster.connect(leader_id);
    let dict_id = dict.object_id;

    let load_thread = thread::spawn(move || {
        let mut seq = 0u64;
        while !load_stop.load(Ordering::Relaxed) {
            let k = format!("rot-k-{seq}");
            let v = format!("rot-v-{seq}");
            load_client
                .dict_put(dict_id, &[(k.as_str(), v.as_str())], false)
                .expect("dict_put during rotation must succeed");
            let got = load_client
                .dict_get(dict_id, &[k.as_str()], false)
                .expect("dict_get during rotation must succeed");
            assert_eq!(
                got[0].as_ref().map(|item| item.value.as_slice()),
                Some(v.as_bytes())
            );
            seq += 1;
            load_ops.store(seq, Ordering::Relaxed);
        }
    });

    // Verify the initial leaf certificate presented by the live leader's Raft listener.
    let leader_raft_addr = cluster.replicas[&leader_id].raft_addr;
    let (probe_connector, initial_leader_leaf_der) = {
        let mtls = cluster.mtls.as_ref().expect("mtls fixture");
        let probe_peer_cfg = mtls.nodes[&follower_id]
            .raft_cfg
            .build()
            .expect("build probe peer mTLS config");
        (
            probe_peer_cfg.connector().clone(),
            mtls.nodes[&leader_id].initial_leaf_der.clone(),
        )
    };
    let before_leader_der = probe_presented_leaf_der(&probe_connector, leader_raft_addr);
    assert_eq!(
        before_leader_der, initial_leader_leaf_der,
        "leader Raft listener must present its initial leaf SVID before rotation"
    );

    // Wait deterministically for background traffic to commit at least one op before rotating.
    let warmup_deadline = Instant::now() + Duration::from_secs(5);
    while committed_ops.load(Ordering::Relaxed) == 0 && Instant::now() < warmup_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        committed_ops.load(Ordering::Relaxed) >= 1,
        "background writer did not commit an initial op within 5s"
    );

    let mut rotated_ders = HashMap::new();
    {
        let mtls = cluster.mtls.as_ref().expect("mtls fixture");
        for id in 1..=3u64 {
            let new_der = mtls.rotate_node_leaf(id);
            rotated_ders.insert(id, new_der);
        }
    }
    assert_ne!(
        rotated_ders[&leader_id], before_leader_der,
        "rotated leader leaf SVID must differ from the initial leaf"
    );

    // Verify the non-restarted leader immediately presents its rotated leaf on a fresh TLS 1.3
    // handshake without restarting the Raft listener.
    let after_leader_der = probe_presented_leaf_der(&probe_connector, leader_raft_addr);
    assert_eq!(
        after_leader_der, rotated_ders[&leader_id],
        "non-restarted leader Raft listener must present the rotated leaf SVID"
    );
    assert_ne!(after_leader_der, before_leader_der);

    // Restart one follower so fresh TLS 1.3 peer handshakes execute with the rotated leaf certs.
    cluster.restart_node(follower_id, false);
    let follower_raft_addr = cluster.replicas[&follower_id].raft_addr;
    let after_follower_der = probe_presented_leaf_der(&probe_connector, follower_raft_addr);
    assert_eq!(
        after_follower_der, rotated_ders[&follower_id],
        "restarted follower Raft listener must present its rotated leaf SVID"
    );

    let ops_after_restart = committed_ops.load(Ordering::Relaxed);
    let post_restart_deadline = Instant::now() + Duration::from_secs(5);
    while committed_ops.load(Ordering::Relaxed) <= ops_after_restart
        && Instant::now() < post_restart_deadline
    {
        thread::sleep(Duration::from_millis(5));
    }

    stop_load.store(true, Ordering::Relaxed);
    load_thread.join().expect("load thread panicked");
    let total_ops = committed_ops.load(Ordering::Relaxed);
    assert!(
        total_ops > ops_after_restart,
        "background writer should have committed ops during and after leaf rotation"
    );

    // Ensure the restarted, rotated follower catches up completely.
    let target_idx = cluster.replicas[&leader_id].raft.applied_index();
    cluster.wait_all_applied(target_idx, Duration::from_secs(15));

    // Transfer leadership to the restarted, rotated follower and verify reads/writes.
    cluster.replicas[&leader_id]
        .raft
        .transfer_leadership(Some(follower_id), Duration::from_secs(15))
        .expect("transfer_leadership to rotated follower");
    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(15), Some(leader_id))
        .expect("rotated follower becomes leader");
    assert_eq!(new_leader, follower_id);

    let mut post_client = cluster.connect(new_leader);
    let last_k = format!("rot-k-{}", total_ops - 1);
    let last_v = format!("rot-v-{}", total_ops - 1);
    let got = post_client
        .dict_get(dict.object_id, &["init", last_k.as_str()], false)
        .expect("post-rotation dict_get on new leader");
    assert_eq!(
        got[0].as_ref().map(|v| v.value.as_slice()),
        Some(b"before-rot".as_slice())
    );
    assert_eq!(
        got[1].as_ref().map(|v| v.value.as_slice()),
        Some(last_v.as_bytes())
    );
    post_client
        .dict_put(dict.object_id, &[("after-rot", "alive")], false)
        .expect("post-rotation write on new leader");
}
