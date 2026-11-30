#![forbid(unsafe_code)]

//! End-to-end peer mTLS 1.3 integration tests and benchmark for `rvisor-infra-data`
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
//! - Same-run rotated 3-trial release benchmark comparing 3-node Plaintext vs Full mTLS 1.3.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ServerConfig};
use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BoundAddress, CreateOrOpenReq, DEFAULT_DATA_SVID_SHARD, DEFAULT_TLS_SERVER_NAME, DataClient,
    DataRaftPeerMtlsConfig, DataRaftStateMachine, DataServer, DataServerHandle, DataService,
    DataServiceConfig, ListenEndpoint, LockMode, ObjectKind, RaftDataLog, SystemClock,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftError, RaftNode, RaftPeerMtlsConfig,
    RaftRpc, ReplicatedLog, TcpTransport, WalDurability,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, MtlsTcpAcceptor,
    MtlsTcpConnector, PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind,
    TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config, now_unix_secs,
};
use rvisor_protocol::LeaderTerm;

const TRUST_DOMAIN: &str = "rvisor.test";
const REGION: &str = "us-west";

/// Generous arm64-safe Raft timings for loopback integration tests.
const HEARTBEAT_MS: u64 = 25;
const ELECTION_MIN_MS: u64 = 500;
const ELECTION_MAX_MS: u64 = 1_000;
const CHECK_QUORUM_MS: u64 = 3_000;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-data-raft-mtls-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tcp_addr(bound: &BoundAddress) -> SocketAddr {
    match bound {
        BoundAddress::Tcp(sa) => *sa,
        #[cfg(unix)]
        BoundAddress::Unix(p) => panic!("expected TCP bound address, got unix://{}", p.display()),
    }
}

fn new_authority(trust_domain: &str) -> TwoLoopAuthority {
    let now = now_unix_secs();
    TwoLoopAuthority::new(
        trust_domain,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap TwoLoopAuthority")
}

fn issue_resolver_with_leaf_der(
    authority: &TwoLoopAuthority,
    role: &SvidRole,
) -> (Arc<RotatingSvidStore>, Vec<u8>) {
    let now = now_unix_secs();
    let svid_id = SvidId::from_role(authority.trust_domain(), role).expect("valid SvidId");
    let leaf = authority
        .issue_leaf(&svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue leaf SVID");
    let leaf_der = leaf.cert_chain_der[0].as_ref().to_vec();
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("RotatingSvidStore::new"));
    (resolver, leaf_der)
}

fn issue_resolver(authority: &TwoLoopAuthority, role: &SvidRole) -> Arc<RotatingSvidStore> {
    issue_resolver_with_leaf_der(authority, role).0
}

fn probe_presented_leaf_der(connector: &MtlsTcpConnector, addr: SocketAddr) -> Vec<u8> {
    let stream = connector
        .connect(addr, DEFAULT_TLS_SERVER_NAME)
        .expect("probe mTLS connect to Raft listener");
    let (conn, _sock) = stream.into_inner();
    conn.peer_certificates()
        .expect("TLS server must present peer certificates")
        .first()
        .expect("non-empty certificate chain")
        .as_ref()
        .to_vec()
}

struct NodeMtlsIdentity {
    raft_cfg: DataRaftPeerMtlsConfig,
    rvdt_server_cfg: Arc<ServerConfig>,
    initial_leaf_der: Vec<u8>,
}

struct MtlsFixture {
    authority: TwoLoopAuthority,
    nodes: HashMap<NodeId, NodeMtlsIdentity>,
    client_cfg: Arc<ClientConfig>,
}

impl MtlsFixture {
    fn new_3node() -> Self {
        let authority = new_authority(TRUST_DOMAIN);
        let mut nodes = HashMap::new();
        for id in 1..=3u64 {
            let role = SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, format!("node-{id}"));
            let (resolver, initial_leaf_der) = issue_resolver_with_leaf_der(&authority, &role);
            let raft_cfg = DataRaftPeerMtlsConfig::new(
                TRUST_DOMAIN,
                REGION,
                Arc::clone(&resolver),
                authority.trust_bundle_store(),
            );
            let rvdt_server_cfg = build_mtls_server_config(
                resolver,
                authority.trust_bundle_store(),
                PeerPolicy::roles_in_region(
                    TRUST_DOMAIN,
                    REGION,
                    [SvidRoleKind::Worker, SvidRoleKind::Log],
                ),
            )
            .expect("build RVDT mTLS server config");
            nodes.insert(
                id,
                NodeMtlsIdentity {
                    raft_cfg,
                    rvdt_server_cfg,
                    initial_leaf_der,
                },
            );
        }

        let client_role = SvidRole::worker(REGION, "w1");
        let client_resolver = issue_resolver(&authority, &client_role);
        let client_cfg = build_mtls_client_config(
            client_resolver,
            authority.trust_bundle_store(),
            PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Log]),
        )
        .expect("build RVDT mTLS client config");

        Self {
            authority,
            nodes,
            client_cfg,
        }
    }

    fn rotate_node_leaf(&self, id: NodeId) -> Vec<u8> {
        let now = now_unix_secs();
        let role = SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, format!("node-{id}"));
        let svid_id = SvidId::from_role(TRUST_DOMAIN, &role).expect("svid_id");
        let next_leaf = self
            .authority
            .issue_leaf(&svid_id, now, DEFAULT_LEAF_TTL_SECS)
            .expect("issue rotated leaf");
        let leaf_der = next_leaf.cert_chain_der[0].as_ref().to_vec();
        self.nodes[&id]
            .raft_cfg
            .rotate_leaf(&next_leaf)
            .expect("rotate_leaf");
        leaf_der
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClusterMode {
    Plain,
    FullMtls,
}

impl ClusterMode {
    fn label(self) -> &'static str {
        match self {
            Self::Plain => "Plain",
            Self::FullMtls => "FullMtls",
        }
    }
}

struct ReplicaNode {
    node_id: NodeId,
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    raft_log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    server: Option<DataServerHandle>,
    client_addr: SocketAddr,
    raft_addr: SocketAddr,
}

struct DataRaftCluster {
    mode: ClusterMode,
    mtls: Option<MtlsFixture>,
    replicas: HashMap<NodeId, ReplicaNode>,
    durability: WalDurability,
    temp_dir: Option<TempDirGuard>,
}

impl DataRaftCluster {
    fn start(label: &str, mode: ClusterMode, durability: WalDurability) -> Self {
        let mtls = match mode {
            ClusterMode::Plain => None,
            ClusterMode::FullMtls => Some(MtlsFixture::new_3node()),
        };
        let temp_dir = if durability == WalDurability::InMemory {
            None
        } else {
            Some(TempDirGuard::new(label))
        };

        let ids: [NodeId; 3] = [1, 2, 3];
        let mut bounds: Vec<(
            NodeId,
            BoundRaftNode<DataRaftStateMachine>,
            Option<RaftPeerMtlsConfig>,
        )> = Vec::with_capacity(3);
        let mut raft_addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);

        for &id in &ids {
            let (bound, peer_mtls) = match &mtls {
                Some(fix) => {
                    let built = fix.nodes[&id]
                        .raft_cfg
                        .build()
                        .expect("build DataRaftPeerMtlsConfig");
                    let b = BoundRaftNode::bind_ephemeral_with_mtls(built.clone())
                        .expect("bind_ephemeral_with_mtls");
                    assert!(b.is_mtls(), "BoundRaftNode must be mTLS");
                    (b, Some(built))
                }
                None => {
                    let b = BoundRaftNode::bind_ephemeral().expect("bind_ephemeral");
                    (b, None)
                }
            };
            raft_addrs.push((id, bound.addr));
            bounds.push((id, bound, peer_mtls));
        }

        let cluster_cfg = ClusterConfig::voters_only(raft_addrs);
        let mut spawned = Vec::with_capacity(3);
        for (id, bound, peer_mtls) in bounds {
            let state_dir = temp_dir
                .as_ref()
                .map(|d| d.path().join(format!("node-{id}")));
            let mut rcfg = RaftConfig::new(id, cluster_cfg.clone(), durability, state_dir);
            rcfg.heartbeat_interval_ms = HEARTBEAT_MS;
            rcfg.election_timeout_min_ms = ELECTION_MIN_MS;
            rcfg.election_timeout_max_ms = ELECTION_MAX_MS;
            rcfg.check_quorum_timeout_ms = CHECK_QUORUM_MS;
            rcfg.default_timeout = Duration::from_secs(10);
            rcfg.lease_reads = true;
            if let Some(m) = peer_mtls {
                rcfg = rcfg.with_peer_mtls(m);
            }
            let node = Arc::new(
                RaftNode::spawn(rcfg, DataRaftStateMachine::new(REGION, 1), Some(bound))
                    .expect("spawn RaftNode"),
            );
            spawned.push((id, node));
        }

        let mut replicas = HashMap::new();
        let mut peer_client_addrs: HashMap<NodeId, String> = HashMap::new();
        for (id, raft) in spawned {
            let raft_addr = raft.local_addr();
            let raft_log = Arc::new(RaftDataLog::from_node(Arc::clone(&raft)));
            let svc_cfg = DataServiceConfig {
                region_name: REGION.into(),
                region_id: 1,
                ..DataServiceConfig::default()
            };
            let svc = Arc::new(
                DataService::with_raft_log(
                    svc_cfg,
                    Arc::clone(&raft_log),
                    Arc::new(MemoryStore::new()),
                    Arc::new(SystemClock::new()),
                )
                .expect("open DataService with RaftDataLog"),
            );
            let server = match &mtls {
                Some(fix) => DataServer::bind_tcp_tls(
                    "127.0.0.1:0",
                    svc,
                    Arc::clone(&fix.nodes[&id].rvdt_server_cfg),
                )
                .expect("DataServer::bind_tcp_tls")
                .spawn(),
                None => DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
                    .expect("DataServer::bind")
                    .spawn(),
            };
            let client_addr = tcp_addr(server.bound_addr());
            peer_client_addrs.insert(id, client_addr.to_string());
            replicas.insert(
                id,
                ReplicaNode {
                    node_id: id,
                    raft,
                    raft_log,
                    server: Some(server),
                    client_addr,
                    raft_addr,
                },
            );
        }

        for r in replicas.values() {
            for (&pid, addr) in &peer_client_addrs {
                r.raft_log.set_peer_addr(pid, addr.clone());
            }
        }

        let cluster = Self {
            mode,
            mtls,
            replicas,
            durability,
            temp_dir,
        };
        cluster
            .wait_for_leader(Duration::from_secs(30), None)
            .expect("initial 3-node Raft leader elected");
        cluster
    }

    fn connect(&self, id: NodeId) -> DataClient {
        let addr = self.replicas[&id].client_addr;
        match (&self.mode, &self.mtls) {
            (ClusterMode::Plain, _) => DataClient::connect_tcp(addr).expect("connect_tcp"),
            (ClusterMode::FullMtls, Some(fix)) => {
                DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&fix.client_cfg))
                    .expect("connect_tcp_tls_default_name")
            }
            (ClusterMode::FullMtls, None) => unreachable!(),
        }
    }

    fn wait_for_leader(&self, timeout: Duration, exclude: Option<NodeId>) -> Option<NodeId> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let best = self
                .replicas
                .iter()
                .filter(|&(&id, r)| {
                    Some(id) != exclude && !r.raft.is_stopped() && r.raft.is_leader()
                })
                .max_by_key(|(_, r)| r.raft.leader_term())
                .map(|(&id, _)| id);
            if let Some(lid) = best
                && self.replicas[&lid].raft.read_index().is_ok()
            {
                return Some(lid);
            }
            thread::sleep(Duration::from_millis(15));
        }
        None
    }

    fn wait_all_applied(&self, target_index: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let all_ok = self
                .replicas
                .values()
                .filter(|r| !r.raft.is_stopped())
                .all(|r| r.raft.applied_index() >= target_index);
            if all_ok {
                return;
            }
            thread::sleep(Duration::from_millis(15));
        }
        let states: Vec<(NodeId, u64, bool)> = self
            .replicas
            .values()
            .map(|r| (r.node_id, r.raft.applied_index(), r.raft.is_stopped()))
            .collect();
        panic!(
            "timed out waiting for active nodes to reach applied_index >= {target_index}; states={states:?}"
        );
    }

    fn kill_node(&mut self, id: NodeId) {
        if let Some(rep) = self.replicas.get_mut(&id) {
            if let Some(srv) = rep.server.take() {
                srv.shutdown();
            }
            rep.raft.kill();
        }
    }

    fn restart_node(&mut self, id: NodeId, wipe_state: bool) {
        self.kill_node(id);
        let raft_addr = self.replicas[&id].raft_addr;
        let mut voter_addrs: Vec<(NodeId, SocketAddr)> = self
            .replicas
            .values()
            .map(|r| (r.node_id, r.raft_addr))
            .collect();
        voter_addrs.sort_unstable_by_key(|&(nid, _)| nid);
        let cluster_cfg = ClusterConfig::voters_only(voter_addrs);

        let state_dir = self
            .temp_dir
            .as_ref()
            .map(|d| d.path().join(format!("node-{id}")));
        if wipe_state && let Some(ref dir) = state_dir {
            let _ = fs::remove_dir_all(dir);
        }

        let peer_mtls = self.mtls.as_ref().map(|fix| {
            fix.nodes[&id]
                .raft_cfg
                .build()
                .expect("build DataRaftPeerMtlsConfig on restart")
        });

        let bound = {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let res = match &peer_mtls {
                    Some(m) => {
                        BoundRaftNode::<DataRaftStateMachine>::bind_with_mtls(raft_addr, m.clone())
                    }
                    None => BoundRaftNode::<DataRaftStateMachine>::bind(raft_addr),
                };
                match res {
                    Ok(b) => break b,
                    Err(_) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(e) => panic!("rebind node {id} at {raft_addr}: {e}"),
                }
            }
        };

        let mut rcfg = RaftConfig::new(id, cluster_cfg, self.durability, state_dir);
        rcfg.heartbeat_interval_ms = HEARTBEAT_MS;
        rcfg.election_timeout_min_ms = ELECTION_MIN_MS;
        rcfg.election_timeout_max_ms = ELECTION_MAX_MS;
        rcfg.check_quorum_timeout_ms = CHECK_QUORUM_MS;
        rcfg.default_timeout = Duration::from_secs(10);
        rcfg.lease_reads = true;
        if let Some(m) = peer_mtls {
            rcfg = rcfg.with_peer_mtls(m);
        }

        let raft = Arc::new(
            RaftNode::spawn(rcfg, DataRaftStateMachine::new(REGION, 1), Some(bound))
                .expect("respawn RaftNode"),
        );
        let raft_log = Arc::new(RaftDataLog::from_node(Arc::clone(&raft)));
        let svc = Arc::new(
            DataService::with_raft_log(
                DataServiceConfig {
                    region_name: REGION.into(),
                    region_id: 1,
                    ..DataServiceConfig::default()
                },
                Arc::clone(&raft_log),
                Arc::new(MemoryStore::new()),
                Arc::new(SystemClock::new()),
            )
            .expect("reopen DataService"),
        );
        let server = match &self.mtls {
            Some(fix) => DataServer::bind_tcp_tls(
                "127.0.0.1:0",
                svc,
                Arc::clone(&fix.nodes[&id].rvdt_server_cfg),
            )
            .expect("rebind DataServer::bind_tcp_tls")
            .spawn(),
            None => DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
                .expect("rebind DataServer::bind")
                .spawn(),
        };
        let client_addr = tcp_addr(server.bound_addr());

        self.replicas.insert(
            id,
            ReplicaNode {
                node_id: id,
                raft,
                raft_log,
                server: Some(server),
                client_addr,
                raft_addr,
            },
        );

        let all_addrs: Vec<(NodeId, String)> = self
            .replicas
            .values()
            .map(|r| (r.node_id, r.client_addr.to_string()))
            .collect();
        for r in self.replicas.values() {
            for (pid, addr) in &all_addrs {
                r.raft_log.set_peer_addr(*pid, addr.clone());
            }
        }
    }
}

impl Drop for DataRaftCluster {
    fn drop(&mut self) {
        for rep in self.replicas.values_mut() {
            if let Some(srv) = rep.server.take() {
                srv.shutdown();
            }
            rep.raft.shutdown();
        }
    }
}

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

// ============================================================================
// 4. Same-run rotated 3-trial benchmark: 3-node Plaintext vs Full mTLS 1.3
// ============================================================================

const BENCH_TRIALS: usize = 3;
const BENCH_WARMUP: Duration = Duration::from_millis(200);
const BENCH_MEASURE: Duration = Duration::from_secs(1);

struct BenchSample {
    rate: f64,
    p50_us: f64,
    p99_us: f64,
}

fn percentile_us(sorted_ns: &[u64], pct: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = ((sorted_ns.len() - 1) as f64 * pct).round() as usize;
    sorted_ns[idx.min(sorted_ns.len() - 1)] as f64 / 1_000.0
}

fn median(vals: &[f64]) -> f64 {
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let n = s.len();
    if n == 0 {
        0.0
    } else if n % 2 == 1 {
        s[n / 2]
    } else {
        (s[n / 2 - 1] + s[n / 2]) / 2.0
    }
}

fn min_max(vals: &[f64]) -> (f64, f64) {
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for &v in vals {
        if v < lo {
            lo = v;
        }
        if v > hi {
            hi = v;
        }
    }
    (lo, hi)
}

fn bench_dict_put(cluster: &DataRaftCluster, leader_id: NodeId, clients: usize) -> BenchSample {
    let mut setup = cluster.connect(leader_id);
    let dict = setup
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "bench", "d-put"))
        .expect("create dict");
    drop(setup);

    let barrier = Arc::new(Barrier::new(clients));
    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::with_capacity(clients);
    let val = vec![b'p'; 64];

    for tid in 0..clients {
        let mut cli = cluster.connect(leader_id);
        let b = Arc::clone(&barrier);
        let s = Arc::clone(&stop);
        let v = val.clone();
        let dict_id = dict.object_id;
        handles.push(thread::spawn(move || {
            let key = format!("k-{tid:02}");
            let mut lats = Vec::with_capacity(32_768);
            b.wait();
            let warmup_end = Instant::now() + BENCH_WARMUP;
            while Instant::now() < warmup_end {
                cli.dict_put(dict_id, &[(key.as_str(), v.as_slice())], false)
                    .expect("warmup dict_put");
            }
            b.wait();
            let start = Instant::now();
            while !s.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                cli.dict_put(dict_id, &[(key.as_str(), v.as_slice())], false)
                    .expect("measure dict_put");
                lats.push(t0.elapsed().as_nanos() as u64);
                if start.elapsed() >= BENCH_MEASURE {
                    s.store(true, Ordering::Relaxed);
                }
            }
            (start.elapsed(), lats)
        }));
    }

    let mut all_lats = Vec::new();
    let mut max_dur = Duration::ZERO;
    for h in handles {
        let (dur, mut lats) = h.join().expect("worker panicked");
        if dur > max_dur {
            max_dur = dur;
        }
        all_lats.append(&mut lats);
    }
    all_lats.sort_unstable();
    let rate = all_lats.len() as f64 / max_dur.as_secs_f64();
    BenchSample {
        rate,
        p50_us: percentile_us(&all_lats, 0.50),
        p99_us: percentile_us(&all_lats, 0.99),
    }
}

fn bench_dict_get(cluster: &DataRaftCluster, leader_id: NodeId, clients: usize) -> BenchSample {
    let mut setup = cluster.connect(leader_id);
    let dict = setup
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "bench", "d-get"))
        .expect("create dict");
    let val = vec![b'g'; 64];
    for i in 0..clients {
        let k = format!("g-{i:02}");
        setup
            .dict_put(dict.object_id, &[(k.as_str(), val.as_slice())], false)
            .expect("seed dict_get");
    }
    drop(setup);

    let barrier = Arc::new(Barrier::new(clients));
    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::with_capacity(clients);

    for tid in 0..clients {
        let mut cli = cluster.connect(leader_id);
        let b = Arc::clone(&barrier);
        let s = Arc::clone(&stop);
        let dict_id = dict.object_id;
        handles.push(thread::spawn(move || {
            let key = format!("g-{tid:02}");
            let mut lats = Vec::with_capacity(65_536);
            b.wait();
            let warmup_end = Instant::now() + BENCH_WARMUP;
            while Instant::now() < warmup_end {
                let got = cli
                    .dict_get(dict_id, &[key.as_str()], false)
                    .expect("warmup dict_get");
                assert!(got[0].is_some());
            }
            b.wait();
            let start = Instant::now();
            while !s.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                let got = cli
                    .dict_get(dict_id, &[key.as_str()], false)
                    .expect("measure dict_get");
                debug_assert!(got[0].is_some());
                lats.push(t0.elapsed().as_nanos() as u64);
                if start.elapsed() >= BENCH_MEASURE {
                    s.store(true, Ordering::Relaxed);
                }
            }
            (start.elapsed(), lats)
        }));
    }

    let mut all_lats = Vec::new();
    let mut max_dur = Duration::ZERO;
    for h in handles {
        let (dur, mut lats) = h.join().expect("worker panicked");
        if dur > max_dur {
            max_dur = dur;
        }
        all_lats.append(&mut lats);
    }
    all_lats.sort_unstable();
    let rate = all_lats.len() as f64 / max_dur.as_secs_f64();
    BenchSample {
        rate,
        p50_us: percentile_us(&all_lats, 0.50),
        p99_us: percentile_us(&all_lats, 0.99),
    }
}

fn bench_ring_append(
    cluster: &DataRaftCluster,
    leader_id: NodeId,
    clients: usize,
    batch: usize,
) -> BenchSample {
    let mut setup = cluster.connect(leader_id);
    let ring = setup
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "bench", "r-app"))
        .expect("create ring");
    drop(setup);

    let barrier = Arc::new(Barrier::new(clients));
    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::with_capacity(clients);

    for _ in 0..clients {
        let mut cli = cluster.connect(leader_id);
        let b = Arc::clone(&barrier);
        let s = Arc::clone(&stop);
        let ring_id = ring.object_id;
        handles.push(thread::spawn(move || {
            let item = vec![b'r'; 64];
            let items: Vec<&[u8]> = vec![item.as_slice(); batch];
            let mut lats = Vec::with_capacity(16_384);
            b.wait();
            let warmup_end = Instant::now() + BENCH_WARMUP;
            while Instant::now() < warmup_end {
                cli.ring_append_batch(ring_id, &items, false)
                    .expect("warmup ring_append");
            }
            b.wait();
            let start = Instant::now();
            while !s.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                cli.ring_append_batch(ring_id, &items, false)
                    .expect("measure ring_append");
                lats.push(t0.elapsed().as_nanos() as u64);
                if start.elapsed() >= BENCH_MEASURE {
                    s.store(true, Ordering::Relaxed);
                }
            }
            (start.elapsed(), lats)
        }));
    }

    let mut all_lats = Vec::new();
    let mut max_dur = Duration::ZERO;
    for h in handles {
        let (dur, mut lats) = h.join().expect("worker panicked");
        if dur > max_dur {
            max_dur = dur;
        }
        all_lats.append(&mut lats);
    }
    all_lats.sort_unstable();
    let total_msgs = (all_lats.len() * batch) as f64;
    let rate = total_msgs / max_dur.as_secs_f64();
    BenchSample {
        rate,
        p50_us: percentile_us(&all_lats, 0.50),
        p99_us: percentile_us(&all_lats, 0.99),
    }
}

#[test]
#[ignore = "benchmark: run with cargo test --release -p rvisor-infra-data --test raft_peer_mtls bench_raft_3node_plaintext_vs_full_mtls -- --ignored --nocapture --test-threads=1"]
fn bench_raft_3node_plaintext_vs_full_mtls() {
    let cases: [(&str, &str); 3] = [
        ("DictPut 64B 16c P=1", "ops/s"),
        ("DictGet 64B 16c P=1 (lease)", "ops/s"),
        ("RingAppend 64B B=64 16c", "msgs/s"),
    ];

    // [case_idx][mode_idx (0=Plain, 1=FullMtls)] -> Vec<BenchSample>
    let mut plain_samples: [Vec<BenchSample>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut mtls_samples: [Vec<BenchSample>; 3] = [Vec::new(), Vec::new(), Vec::new()];

    println!(
        "\n=== 3-Node rvisor-infra-data Raft: Plaintext vs Full mTLS 1.3 (WalDurability::InMemory, lease_reads=true, {BENCH_TRIALS} rotated trials) ==="
    );

    for trial in 0..BENCH_TRIALS {
        let order = if trial % 2 == 0 {
            [ClusterMode::Plain, ClusterMode::FullMtls]
        } else {
            [ClusterMode::FullMtls, ClusterMode::Plain]
        };

        for mode in order {
            let cluster = DataRaftCluster::start(
                &format!("bench-t{trial}-{}", mode.label()),
                mode,
                WalDurability::InMemory,
            );
            let leader_id = cluster
                .wait_for_leader(Duration::from_secs(15), None)
                .expect("bench leader elected");

            let s0 = bench_dict_put(&cluster, leader_id, 16);
            let s1 = bench_dict_get(&cluster, leader_id, 16);
            let s2 = bench_ring_append(&cluster, leader_id, 16, 64);

            for (idx, s) in [s0, s1, s2].into_iter().enumerate() {
                println!(
                    "trial={} mode={:<8} case={:<28} rate={:>10.0} {:<6} p50={:>7.1}us p99={:>8.1}us",
                    trial,
                    mode.label(),
                    cases[idx].0,
                    s.rate,
                    cases[idx].1,
                    s.p50_us,
                    s.p99_us
                );
                match mode {
                    ClusterMode::Plain => plain_samples[idx].push(s),
                    ClusterMode::FullMtls => mtls_samples[idx].push(s),
                }
            }
            drop(cluster);
        }
    }

    println!("\n--- Summary (median [min-max] across {BENCH_TRIALS} rotated trials) ---");
    println!(
        "{:<28} | {:<26} | {:<26} | {:>10} | {:>14} | {:>14}",
        "Workload",
        "Plain (rate)",
        "FullMtls (rate)",
        "mTLS/Plain",
        "p50 P / M (us)",
        "p99 P / M (us)"
    );
    println!("{}", "-".repeat(122));
    for idx in 0..cases.len() {
        let p_rates: Vec<f64> = plain_samples[idx].iter().map(|s| s.rate).collect();
        let m_rates: Vec<f64> = mtls_samples[idx].iter().map(|s| s.rate).collect();
        let p_med = median(&p_rates);
        let m_med = median(&m_rates);
        let (p_lo, p_hi) = min_max(&p_rates);
        let (m_lo, m_hi) = min_max(&m_rates);
        let ratio = if p_med > 0.0 { m_med / p_med } else { 0.0 };

        let p_p50 = median(
            &plain_samples[idx]
                .iter()
                .map(|s| s.p50_us)
                .collect::<Vec<_>>(),
        );
        let m_p50 = median(
            &mtls_samples[idx]
                .iter()
                .map(|s| s.p50_us)
                .collect::<Vec<_>>(),
        );
        let p_p99 = median(
            &plain_samples[idx]
                .iter()
                .map(|s| s.p99_us)
                .collect::<Vec<_>>(),
        );
        let m_p99 = median(
            &mtls_samples[idx]
                .iter()
                .map(|s| s.p99_us)
                .collect::<Vec<_>>(),
        );

        println!(
            "{:<28} | {:>8.0} [{:>7.0}-{:>7.0}] | {:>8.0} [{:>7.0}-{:>7.0}] | {:>9.3}x | {:>6.1} / {:<6.1} | {:>6.1} / {:<6.1}",
            cases[idx].0, p_med, p_lo, p_hi, m_med, m_lo, m_hi, ratio, p_p50, m_p50, p_p99, m_p99
        );
    }
}
