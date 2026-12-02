#![forbid(unsafe_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, NoopStateMachine, RaftConfig, RaftError, RaftNode,
    RaftPeerMtlsConfig, RaftRpc, ReplicatedLog, ReplicatedShardLog, StateMachine, TcpTransport,
    WalDurability,
};
use rvisor_infra_log::{LogMtlsConfig, LogPeerRole, SHARD_SM_VERSION_V2};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_ROOT_TTL_SECS, MtlsTcpAcceptor, MtlsTcpConnector,
    PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TwoLoopAuthority,
    build_mtls_client_config, build_mtls_server_config, now_unix_secs,
};
use rvisor_protocol::{LeaderTerm, ShardId};

const TRUST_DOMAIN: &str = "rvisor.internal";
const REGION: &str = "us-west";
const SHARD_0: &str = "shard-0";
const SHARD_1: &str = "shard-1";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-raft-peer-mtls-{prefix}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn child(&self, name: &str) -> PathBuf {
        let p = self.path.join(name);
        fs::create_dir_all(&p).expect("create child dir");
        p
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn bootstrap_authority(trust_domain: &str, now: i64) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        trust_domain,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap TwoLoopAuthority")
}

fn issue_resolver(
    auth: &TwoLoopAuthority,
    trust_domain: &str,
    role: &SvidRole,
    now: i64,
    ttl_secs: i64,
) -> (SvidId, Arc<RotatingSvidStore>) {
    let id = SvidId::from_role(trust_domain, role).expect("valid SvidId");
    let leaf = auth
        .issue_leaf(&id, now - 60, ttl_secs)
        .expect("issue leaf SVID");
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("create RotatingSvidStore"));
    (id, resolver)
}

fn make_log_raft_mtls(
    auth: &TwoLoopAuthority,
    shard: &str,
    node_name: &str,
    now: i64,
) -> (SvidId, Arc<RotatingSvidStore>, RaftPeerMtlsConfig) {
    let (id, resolver) = issue_resolver(
        auth,
        TRUST_DOMAIN,
        &SvidRole::log(REGION, shard, node_name),
        now,
        3600,
    );
    let log_cfg = LogMtlsConfig::new(
        TRUST_DOMAIN,
        REGION,
        Arc::clone(&resolver),
        auth.trust_bundle_store(),
    )
    .with_expected_shard(shard)
    .with_allowed_roles(LogPeerRole::raft_peers_only())
    .with_handshake_timeout(Duration::from_secs(2));
    let raft_mtls = RaftPeerMtlsConfig::from_log_mtls(&log_cfg).expect("from_log_mtls");
    (id, resolver, raft_mtls)
}

/// Simple deterministic state machine with non-empty snapshots so `compact_up_to`
/// and `InstallSnapshot` are exercised end-to-end.
#[derive(Default)]
struct LogVecStateMachine {
    entries: Vec<(u64, Vec<u8>)>,
}

impl StateMachine for LogVecStateMachine {
    fn apply(&mut self, index: u64, _term: LeaderTerm, payload: &[u8]) -> Vec<u8> {
        self.entries.push((index, payload.to_vec()));
        index.to_le_bytes().to_vec()
    }

    fn encode_snapshot(&self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for (idx, payload) in &self.entries {
            out.extend_from_slice(&idx.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(payload);
        }
        Ok(out)
    }

    fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), String> {
        if bytes.len() < 4 {
            return Err("snapshot too short".into());
        }
        let count = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
        let mut pos = 4;
        let mut restored = Vec::with_capacity(count);
        for _ in 0..count {
            if pos + 12 > bytes.len() {
                return Err("truncated snapshot entry header".into());
            }
            let idx = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
            let len = u32::from_le_bytes(bytes[pos + 8..pos + 12].try_into().unwrap()) as usize;
            pos += 12;
            if pos + len > bytes.len() {
                return Err("truncated snapshot entry payload".into());
            }
            restored.push((idx, bytes[pos..pos + len].to_vec()));
            pos += len;
        }
        self.entries = restored;
        Ok(())
    }
}

struct NodeGuard<S: StateMachine> {
    nodes: Vec<RaftNode<S>>,
}

impl<S: StateMachine> NodeGuard<S> {
    fn new(nodes: Vec<RaftNode<S>>) -> Self {
        Self { nodes }
    }

    fn push(&mut self, node: RaftNode<S>) {
        self.nodes.push(node);
    }

    fn wait_for_leader(&self, timeout: Duration) -> usize {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            for (idx, n) in self.nodes.iter().enumerate() {
                if n.is_leader() && n.leader_id() == Some(n.node_id()) {
                    return idx;
                }
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!("no leader elected within {timeout:?}");
    }

    fn shutdown_all(&mut self) {
        for n in &self.nodes {
            n.shutdown();
        }
    }
}

impl<S: StateMachine> Drop for NodeGuard<S> {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

fn fast_raft_config(
    node_id: NodeId,
    cluster: ClusterConfig,
    state_dir: PathBuf,
    mtls: RaftPeerMtlsConfig,
) -> RaftConfig {
    let mut cfg = RaftConfig::new(node_id, cluster, WalDurability::WriteOnly, Some(state_dir))
        .with_peer_mtls(mtls);
    cfg.heartbeat_interval_ms = 25;
    cfg.election_timeout_min_ms = 120;
    cfg.election_timeout_max_ms = 240;
    cfg.check_quorum_timeout_ms = 500;
    cfg.default_timeout = Duration::from_secs(5);
    cfg
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    pred()
}

// ============================================================================
// 1. 3-node mTLS Raft cluster end-to-end
// ============================================================================

#[test]
fn mtls_three_node_cluster_end_to_end_snapshot_learner_and_partition_heal() {
    let dir = TempDirGuard::new("e2e");
    let now = now_unix_secs();
    let auth = bootstrap_authority(TRUST_DOMAIN, now);

    let mut bound = Vec::new();
    let mut mtls_cfgs = Vec::new();
    for id in 1..=3u64 {
        let (_svid, _resolver, mtls) =
            make_log_raft_mtls(&auth, SHARD_0, &format!("node-{id}"), now);
        let b = BoundRaftNode::<LogVecStateMachine>::bind_ephemeral_with_mtls(mtls.clone())
            .expect("bind mTLS node");
        assert!(b.is_mtls());
        bound.push((id, b));
        mtls_cfgs.push(mtls);
    }

    let addrs: Vec<(NodeId, SocketAddr)> = bound.iter().map(|(id, b)| (*id, b.addr)).collect();
    let cluster = ClusterConfig::voters_only(addrs);

    let mut nodes = Vec::new();
    for ((id, b), mtls) in bound.into_iter().zip(mtls_cfgs) {
        let cfg = fast_raft_config(id, cluster.clone(), dir.child(&format!("n{id}")), mtls);
        let node = RaftNode::spawn(cfg, LogVecStateMachine::default(), Some(b))
            .expect("spawn mTLS RaftNode");
        nodes.push(node);
    }
    let mut guard = NodeGuard::new(nodes);

    // 1) Elect leader & propose/commit entries over mTLS.
    let leader_idx = guard.wait_for_leader(Duration::from_secs(5));
    let mut last_idx = 0;
    for i in 0..10u32 {
        let receipt = guard.nodes[leader_idx]
            .propose(format!("entry-{i}").into_bytes())
            .expect("propose over mTLS");
        last_idx = receipt.index;
    }

    // 2) Linearizable read_index over mTLS.
    let read_idx = guard.nodes[leader_idx]
        .read_index()
        .expect("read_index over mTLS");
    assert!(read_idx >= last_idx);

    // Wait for all 3 voters to apply up to last_idx.
    assert!(
        wait_until(Duration::from_secs(5), || {
            guard.nodes.iter().all(|n| n.applied_index() >= last_idx)
        }),
        "all 3 voters must apply up to {last_idx}"
    );

    // 3) Compact / snapshot on leader so a newly added learner requires InstallSnapshot.
    guard.nodes[leader_idx]
        .compact_up_to(last_idx)
        .expect("compact_up_to on leader");
    assert!(guard.nodes[leader_idx].snapshot_index() >= last_idx);

    // Propose a couple more tail entries after the snapshot.
    let tail_receipt = guard.nodes[leader_idx]
        .propose(b"after-snapshot-tail".to_vec())
        .expect("propose tail entry");
    let tail_idx = tail_receipt.index;

    // 4) Add learner node 4 over mTLS (exercises InstallSnapshot + tail AppendEntries).
    let (_svid4, _res4, mtls4) = make_log_raft_mtls(&auth, SHARD_0, "node-4", now);
    let b4 = BoundRaftNode::<LogVecStateMachine>::bind_ephemeral_with_mtls(mtls4.clone())
        .expect("bind mTLS learner");
    let addr4 = b4.addr;
    let cfg4 = fast_raft_config(4, cluster.clone(), dir.child("n4"), mtls4);
    let node4 =
        RaftNode::spawn(cfg4, LogVecStateMachine::default(), Some(b4)).expect("spawn mTLS learner");
    guard.push(node4);

    guard.nodes[leader_idx]
        .add_learner(4, addr4)
        .expect("add_learner over mTLS");

    assert!(
        wait_until(Duration::from_secs(5), || {
            guard.nodes[3].applied_index() >= tail_idx
        }),
        "mTLS learner must catch up via InstallSnapshot + tail replication (got {}, want >= {})",
        guard.nodes[3].applied_index(),
        tail_idx
    );
    let learner_count = guard.nodes[3]
        .query_state(|sm| sm.entries.len())
        .expect("query learner state");
    assert_eq!(
        learner_count, 11,
        "learner must have all 11 applied entries"
    );

    // 5) Partition a follower, commit while partitioned, then heal and verify TLS reconnect.
    let follower_idx = (0..3).find(|&i| i != leader_idx).unwrap();
    guard.nodes[follower_idx].set_partitioned(true);

    let post_part_receipt = guard.nodes[leader_idx]
        .propose(b"during-partition".to_vec())
        .expect("propose with 2/3 quorum while follower partitioned");
    let post_part_idx = post_part_receipt.index;

    // Heal partition; follower must establish a fresh mTLS handshake and catch up.
    guard.nodes[follower_idx].set_partitioned(false);
    assert!(
        wait_until(Duration::from_secs(5), || {
            guard.nodes[follower_idx].applied_index() >= post_part_idx
        }),
        "healed follower must reconnect over mTLS and apply up to {post_part_idx}"
    );

    // Clean shutdown.
    guard.shutdown_all();
}

// ============================================================================
// 2. Fail-closed security & peer authorization
// ============================================================================

#[test]
fn mtls_rejects_plaintext_untrusted_ca_and_unauthorized_peer_svids() {
    let now = now_unix_secs();
    let auth_a = bootstrap_authority(TRUST_DOMAIN, now);
    let auth_b = bootstrap_authority(TRUST_DOMAIN, now); // Separate untrusted CA

    let (_svid1, _res1, shard0_mtls) = make_log_raft_mtls(&auth_a, SHARD_0, "node-1", now);
    let (_svid2, _res2, shard0_peer_mtls) = make_log_raft_mtls(&auth_a, SHARD_0, "node-2", now);
    let (_svid_wrong_shard, _res_ws, shard1_mtls) =
        make_log_raft_mtls(&auth_a, SHARD_1, "node-9", now);
    let (_svid_untrusted, _res_un, untrusted_ca_mtls) =
        make_log_raft_mtls(&auth_b, SHARD_0, "node-evil", now);

    // Wrong role (Scheduler instead of Log) under the SAME trusted CA.
    let (_sched_id, sched_res) = issue_resolver(
        &auth_a,
        TRUST_DOMAIN,
        &SvidRole::scheduler(REGION, "sched-1"),
        now,
        3600,
    );
    let sched_server_cfg = build_mtls_server_config(
        Arc::clone(&sched_res),
        auth_a.trust_bundle_store(),
        PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Log]),
    )
    .expect("sched server cfg");
    let sched_client_cfg = build_mtls_client_config(
        Arc::clone(&sched_res),
        auth_a.trust_bundle_store(),
        PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Log]),
    )
    .expect("sched client cfg");
    let sched_mtls = RaftPeerMtlsConfig::with_default_server_name(
        MtlsTcpAcceptor::new(sched_server_cfg).with_handshake_timeout(Duration::from_secs(2)),
        MtlsTcpConnector::new(sched_client_cfg)
            .with_connect_timeout(Duration::from_secs(2))
            .with_handshake_timeout(Duration::from_secs(2)),
    );

    let (srv_tx, srv_rx) = mpsc::channel::<RaftRpc>();
    let mut server = TcpTransport::bind_with_mtls(
        "127.0.0.1:0".parse().unwrap(),
        shard0_mtls.clone(),
        move |rpc| srv_tx.send(rpc).is_ok(),
    )
    .expect("bind mTLS server");
    assert!(server.is_mtls());
    let server_addr = server.local_addr();

    let vote_rpc = RaftRpc::RequestVote {
        term: LeaderTerm(1),
        candidate_id: 99,
        last_log_index: 0,
        last_log_term: LeaderTerm(0),
        force: false,
    };
    let vote_frame = vote_rpc.encode_frame().expect("encode vote frame");

    // 2a) Plaintext peer is rejected by mTLS server.
    let mut plain_client =
        TcpTransport::bind("127.0.0.1:0".parse().unwrap(), |_| true).expect("bind plain client");
    assert!(!plain_client.is_mtls());
    plain_client.register_peer(1, server_addr);
    plain_client.send_frame(1, vote_frame.clone());
    assert!(
        srv_rx.recv_timeout(Duration::from_millis(250)).is_err(),
        "plaintext peer must be rejected by mTLS transport"
    );
    plain_client.shutdown();

    // 2b) Peer signed by untrusted CA is rejected at TLS handshake.
    let mut untrusted_client =
        TcpTransport::bind_with_mtls("127.0.0.1:0".parse().unwrap(), untrusted_ca_mtls, |_| true)
            .expect("bind untrusted client");
    untrusted_client.register_peer(1, server_addr);
    untrusted_client.send_frame(1, vote_frame.clone());
    assert!(
        srv_rx.recv_timeout(Duration::from_millis(250)).is_err(),
        "untrusted CA peer must be rejected at TLS handshake"
    );
    untrusted_client.shutdown();

    // 2c) Peer with wrong role (Scheduler) is rejected by `LogPeerRole::raft_peers_only()`.
    let mut sched_client =
        TcpTransport::bind_with_mtls("127.0.0.1:0".parse().unwrap(), sched_mtls, |_| true)
            .expect("bind scheduler client");
    sched_client.register_peer(1, server_addr);
    sched_client.send_frame(1, vote_frame.clone());
    assert!(
        srv_rx.recv_timeout(Duration::from_millis(250)).is_err(),
        "wrong role peer (Scheduler) must be rejected"
    );
    sched_client.shutdown();

    // 2d) Inbound rejection: wrong-shard client (shard-1) connecting to shard-0 server fails
    //     both outbound (on client) and inbound (on server) `peer_verifier`.
    //     Test specifically inbound rejection by giving the wrong-shard client a permissive
    //     client verifier so the handshake completes and the SERVER's `peer_verifier` rejects it.
    let (_ws_id, ws_res) = issue_resolver(
        &auth_a,
        TRUST_DOMAIN,
        &SvidRole::log(REGION, SHARD_1, "node-ws"),
        now,
        3600,
    );
    let ws_log_no_shard_check = LogMtlsConfig::new(
        TRUST_DOMAIN,
        REGION,
        Arc::clone(&ws_res),
        auth_a.trust_bundle_store(),
    )
    .with_allowed_roles(LogPeerRole::raft_peers_only())
    .with_handshake_timeout(Duration::from_secs(2));
    let ws_permissive_mtls =
        RaftPeerMtlsConfig::from_log_mtls(&ws_log_no_shard_check).expect("permissive ws mtls");

    let mut ws_client = TcpTransport::bind_with_mtls(
        "127.0.0.1:0".parse().unwrap(),
        ws_permissive_mtls.clone(),
        |_| true,
    )
    .expect("bind wrong-shard client");
    ws_client.register_peer(1, server_addr);
    ws_client.send_frame(1, vote_frame.clone());
    assert!(
        srv_rx.recv_timeout(Duration::from_millis(250)).is_err(),
        "inbound peer_verifier must reject wrong-shard client"
    );
    ws_client.shutdown();

    // 2e) Outbound rejection: shard-0 client connecting to a permissive wrong-shard (shard-1)
    //     server must reject the server via its outbound `peer_verifier` before sending frames.
    let (ws_srv_tx, ws_srv_rx) = mpsc::channel::<RaftRpc>();
    let mut ws_server = TcpTransport::bind_with_mtls(
        "127.0.0.1:0".parse().unwrap(),
        ws_permissive_mtls,
        move |rpc| ws_srv_tx.send(rpc).is_ok(),
    )
    .expect("bind wrong-shard server");
    let mut shard0_client = TcpTransport::bind_with_mtls(
        "127.0.0.1:0".parse().unwrap(),
        shard0_peer_mtls.clone(),
        |_| true,
    )
    .expect("bind shard-0 client");
    shard0_client.register_peer(9, ws_server.local_addr());
    shard0_client.send_frame(9, vote_frame.clone());
    assert!(
        ws_srv_rx.recv_timeout(Duration::from_millis(250)).is_err(),
        "outbound peer_verifier must reject wrong-shard server before writing frames"
    );

    // 2f) Sanity check: authorized same-shard peer succeeds immediately!
    shard0_client.register_peer(1, server_addr);
    shard0_client.send_frame(1, vote_frame);
    let got = srv_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("authorized same-shard peer must succeed");
    assert_eq!(got, vote_rpc);

    drop(shard1_mtls);
    shard0_client.shutdown();
    ws_server.shutdown();
    server.shutdown();
}

#[test]
fn raft_node_spawn_fails_closed_on_mtls_config_with_plaintext_bound_node() {
    let now = now_unix_secs();
    let auth = bootstrap_authority(TRUST_DOMAIN, now);
    let (_svid, _res, mtls) = make_log_raft_mtls(&auth, SHARD_0, "node-1", now);

    // Bind a PLAINTEXT BoundRaftNode, then pass `config.peer_mtls = Some(...)`.
    let plain_bound = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().expect("bind plain");
    assert!(!plain_bound.is_mtls());
    let cluster = ClusterConfig::voters_only(vec![(1, plain_bound.addr)]);
    let cfg = RaftConfig::new(1, cluster, WalDurability::InMemory, None).with_peer_mtls(mtls);

    let err = match RaftNode::spawn(cfg, NoopStateMachine, Some(plain_bound)) {
        Ok(node) => {
            node.shutdown();
            panic!(
                "RaftNode::spawn must fail closed when peer_mtls is set on plaintext BoundRaftNode"
            );
        }
        Err(err) => err,
    };
    assert!(
        matches!(err, RaftError::InvalidConfig(_)),
        "expected RaftError::InvalidConfig, got {err:?}"
    );
}

// ============================================================================
// 3. Zero-downtime Loop 2 leaf SVID rotation
// ============================================================================

#[test]
fn mtls_zero_downtime_leaf_svid_rotation_continues_replication() {
    let dir = TempDirGuard::new("rotation");
    let now = now_unix_secs();
    let auth = bootstrap_authority(TRUST_DOMAIN, now);

    let mut bound = Vec::new();
    let mut resolvers = Vec::new();
    let mut svid_ids = Vec::new();
    let mut mtls_cfgs = Vec::new();
    for id in 1..=3u64 {
        let (svid_id, resolver, mtls) =
            make_log_raft_mtls(&auth, SHARD_0, &format!("rot-node-{id}"), now);
        let b = BoundRaftNode::<LogVecStateMachine>::bind_ephemeral_with_mtls(mtls.clone())
            .expect("bind mTLS node");
        bound.push((id, b));
        resolvers.push(resolver);
        svid_ids.push(svid_id);
        mtls_cfgs.push(mtls);
    }

    let addrs: Vec<(NodeId, SocketAddr)> = bound.iter().map(|(id, b)| (*id, b.addr)).collect();
    let cluster = ClusterConfig::voters_only(addrs);

    let mut nodes = Vec::new();
    for ((id, b), mtls) in bound.into_iter().zip(mtls_cfgs) {
        let cfg = fast_raft_config(id, cluster.clone(), dir.child(&format!("n{id}")), mtls);
        nodes.push(
            RaftNode::spawn(cfg, LogVecStateMachine::default(), Some(b)).expect("spawn mTLS node"),
        );
    }
    let mut guard = NodeGuard::new(nodes);

    let leader_idx = guard.wait_for_leader(Duration::from_secs(5));
    let before = guard.nodes[leader_idx]
        .propose(b"before-rotation".to_vec())
        .expect("propose before rotation");

    assert!(wait_until(Duration::from_secs(5), || {
        guard
            .nodes
            .iter()
            .all(|n| n.applied_index() >= before.index)
    }));

    // Rotate leaf SVIDs on ALL 3 nodes in place without restarting any RaftNode.
    for i in 0..3 {
        let next_leaf = auth
            .issue_leaf(&svid_ids[i], now - 10, 7200)
            .expect("issue rotated leaf");
        resolvers[i]
            .update(&next_leaf)
            .expect("rotate leaf SVID in RotatingSvidStore");
    }

    // Force a follower to tear down and re-handshake using the newly rotated leaf SVIDs.
    let follower_idx = (0..3).find(|&i| i != leader_idx).unwrap();
    guard.nodes[follower_idx].set_partitioned(true);
    thread::sleep(Duration::from_millis(60));
    guard.nodes[follower_idx].set_partitioned(false);

    let after = guard.nodes[leader_idx]
        .propose(b"after-rotation".to_vec())
        .expect("propose after leaf rotation");

    assert!(
        wait_until(Duration::from_secs(5), || {
            guard.nodes.iter().all(|n| n.applied_index() >= after.index)
        }),
        "all nodes must continue replicating after zero-downtime leaf SVID rotation"
    );

    guard.shutdown_all();
}

// ============================================================================
// 4. mTLS ReplicatedShardLog capability probe (RVCP)
// ============================================================================

#[test]
fn mtls_replicated_shard_log_capability_probe_succeeds_over_tls_and_fails_closed_in_plaintext() {
    let dir = TempDirGuard::new("shard-rvcp");
    let now = now_unix_secs();
    let auth = bootstrap_authority(TRUST_DOMAIN, now);
    let shard_id: ShardId = 0;

    let mut bound = Vec::new();
    let mut mtls_cfgs = Vec::new();
    for id in 1..=3u64 {
        let (_svid, _res, mtls) =
            make_log_raft_mtls(&auth, SHARD_0, &format!("shard-node-{id}"), now);
        let b = ReplicatedShardLog::bind_ephemeral_with_mtls(mtls.clone())
            .expect("bind mTLS ReplicatedShardLog");
        bound.push((id, b));
        mtls_cfgs.push(mtls);
    }

    let addrs: Vec<(NodeId, SocketAddr)> = bound.iter().map(|(id, b)| (*id, b.addr)).collect();
    let cluster = ClusterConfig::voters_only(addrs);

    let mut shards = Vec::new();
    for ((id, b), mtls) in bound.into_iter().zip(mtls_cfgs) {
        let cfg = fast_raft_config(id, cluster.clone(), dir.child(&format!("s{id}")), mtls);
        let shard = ReplicatedShardLog::spawn(shard_id, cfg, Some(b))
            .expect("spawn mTLS ReplicatedShardLog");
        shards.push(shard);
    }

    // Wait for leader election.
    let leader_idx = {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut found = None;
        while Instant::now() < deadline {
            if let Some(idx) = shards
                .iter()
                .position(|s| s.is_leader() && s.leader_id() == Some(s.node_id()))
            {
                found = Some(idx);
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        found.expect("shard leader elected")
    };

    // The group runs at V2, so the leader admits a learner only once the "RVCP" probe has told
    // it the learner supports V2. Both ends of that probe speak mTLS here.
    assert_eq!(
        shards[leader_idx]
            .applied_state_machine_version()
            .expect("applied version"),
        SHARD_SM_VERSION_V2
    );
    let (_svid, _res, mtls4) = make_log_raft_mtls(&auth, SHARD_0, "shard-node-4", now);
    let bound4 =
        ReplicatedShardLog::bind_ephemeral_with_mtls(mtls4.clone()).expect("bind mTLS learner");
    let addr4 = bound4.addr;
    let mut cluster4 = cluster;
    cluster4.learners.push(4);
    cluster4.addrs.push((4, addr4));
    let learner = ReplicatedShardLog::spawn(
        shard_id,
        fast_raft_config(4, cluster4, dir.child("s4"), mtls4),
        Some(bound4),
    )
    .expect("spawn mTLS learner");
    // A membership change needs the leader's own first entry committed, and the probe has a
    // short timeout, so on a busy host it may need another try.
    let deadline = Instant::now() + Duration::from_secs(10);
    while let Err(err) = shards[leader_idx].add_learner(4, addr4) {
        let another_try = matches!(err, RaftError::ConfChangeInProgress)
            || matches!(&err, RaftError::StateMachine(m) if m.contains("shard capability unsupported"));
        assert!(
            another_try && Instant::now() < deadline,
            "the leader must learn the learner's version over the TLS 1.3 RVCP probe: {err:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
    shards.push(learner);

    // Fail-closed check: a plaintext "RVCP" probe against an mTLS shard listener must NOT receive
    // a capability reply.
    let target_addr = shards[leader_idx].local_addr();
    let mut plain = TcpStream::connect_timeout(&target_addr, Duration::from_secs(1))
        .expect("tcp connect to mTLS listener");
    let _ = plain.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = plain.set_write_timeout(Some(Duration::from_millis(500)));
    let _ = plain.write_all(b"RVCP");
    let mut reply = [0u8; 6];
    let res = plain.read_exact(&mut reply);
    assert!(
        res.is_err() || &reply[0..4] != b"RVCP",
        "plaintext RVCP probe against mTLS shard listener must fail closed, got {res:?} {reply:?}"
    );

    for s in &shards {
        s.shutdown();
    }
    let _ = dir.path();
}
