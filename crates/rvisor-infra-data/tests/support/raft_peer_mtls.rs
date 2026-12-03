//! Shared 3-node mTLS 1.3 Raft cluster harness for `tests/raft_peer_mtls.rs` and
//! `benches/raft_peer_mtls.rs`.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ServerConfig};
use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BoundAddress, DEFAULT_DATA_SVID_SHARD, DEFAULT_TLS_SERVER_NAME, DataClient,
    DataRaftPeerMtlsConfig, DataRaftStateMachine, DataServer, DataServerHandle, DataService,
    DataServiceConfig, ListenEndpoint, RaftDataLog, SystemClock,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, RaftPeerMtlsConfig, ReplicatedLog,
    WalDurability,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, MtlsTcpConnector,
    PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TwoLoopAuthority,
    build_mtls_client_config, build_mtls_server_config, now_unix_secs,
};

const PROPOSAL_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) const TRUST_DOMAIN: &str = "rvisor.test";
pub(crate) const REGION: &str = "us-west";

/// Generous arm64-safe Raft timings for loopback integration tests.
pub(crate) const HEARTBEAT_MS: u64 = 25;
pub(crate) const ELECTION_MIN_MS: u64 = 500;
pub(crate) const ELECTION_MAX_MS: u64 = 1_000;
pub(crate) const CHECK_QUORUM_MS: u64 = 3_000;

pub(crate) struct TempDirGuard(PathBuf);

impl TempDirGuard {
    pub(crate) fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-data-raft-mtls-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn tcp_addr(bound: &BoundAddress) -> SocketAddr {
    match bound {
        BoundAddress::Tcp(sa) => *sa,
        #[cfg(unix)]
        BoundAddress::Unix(p) => panic!("expected TCP bound address, got unix://{}", p.display()),
    }
}

pub(crate) fn new_authority(trust_domain: &str) -> TwoLoopAuthority {
    let now = now_unix_secs();
    TwoLoopAuthority::new(
        trust_domain,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap TwoLoopAuthority")
}

pub(crate) fn issue_resolver_with_leaf_der(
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

pub(crate) fn issue_resolver(
    authority: &TwoLoopAuthority,
    role: &SvidRole,
) -> Arc<RotatingSvidStore> {
    issue_resolver_with_leaf_der(authority, role).0
}

pub(crate) fn probe_presented_leaf_der(connector: &MtlsTcpConnector, addr: SocketAddr) -> Vec<u8> {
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

pub(crate) struct NodeMtlsIdentity {
    pub(crate) raft_cfg: DataRaftPeerMtlsConfig,
    pub(crate) rvdt_server_cfg: Arc<ServerConfig>,
    pub(crate) initial_leaf_der: Vec<u8>,
}

pub(crate) struct MtlsFixture {
    pub(crate) authority: TwoLoopAuthority,
    pub(crate) nodes: HashMap<NodeId, NodeMtlsIdentity>,
    pub(crate) client_cfg: Arc<ClientConfig>,
}

impl MtlsFixture {
    pub(crate) fn new_3node() -> Self {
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

    pub(crate) fn rotate_node_leaf(&self, id: NodeId) -> Vec<u8> {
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
pub(crate) enum ClusterMode {
    Plain,
    FullMtls,
}

impl ClusterMode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Plain => "Plain",
            Self::FullMtls => "FullMtls",
        }
    }
}

pub(crate) struct ReplicaNode {
    pub(crate) node_id: NodeId,
    pub(crate) raft: Arc<RaftNode<DataRaftStateMachine>>,
    pub(crate) raft_log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    pub(crate) server: Option<DataServerHandle>,
    pub(crate) client_addr: SocketAddr,
    pub(crate) raft_addr: SocketAddr,
}

pub(crate) struct DataRaftCluster {
    pub(crate) mode: ClusterMode,
    pub(crate) mtls: Option<MtlsFixture>,
    pub(crate) replicas: HashMap<NodeId, ReplicaNode>,
    pub(crate) durability: WalDurability,
    pub(crate) temp_dir: Option<TempDirGuard>,
}

impl DataRaftCluster {
    pub(crate) fn start(label: &str, mode: ClusterMode, durability: WalDurability) -> Self {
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
            rcfg.default_timeout = PROPOSAL_TIMEOUT;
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
            let raft_log = Arc::new(
                RaftDataLog::from_node(Arc::clone(&raft)).with_proposal_timeout(PROPOSAL_TIMEOUT),
            );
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

    pub(crate) fn connect(&self, id: NodeId) -> DataClient {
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

    pub(crate) fn wait_for_leader(
        &self,
        timeout: Duration,
        exclude: Option<NodeId>,
    ) -> Option<NodeId> {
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

    pub(crate) fn wait_all_applied(&self, target_index: u64, timeout: Duration) {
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

    pub(crate) fn kill_node(&mut self, id: NodeId) {
        if let Some(rep) = self.replicas.get_mut(&id) {
            if let Some(srv) = rep.server.take() {
                srv.shutdown();
            }
            rep.raft.kill();
        }
    }

    pub(crate) fn restart_node(&mut self, id: NodeId, wipe_state: bool) {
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
        rcfg.default_timeout = PROPOSAL_TIMEOUT;
        rcfg.lease_reads = true;
        if let Some(m) = peer_mtls {
            rcfg = rcfg.with_peer_mtls(m);
        }

        let raft = Arc::new(
            RaftNode::spawn(rcfg, DataRaftStateMachine::new(REGION, 1), Some(bound))
                .expect("respawn RaftNode"),
        );
        let raft_log = Arc::new(
            RaftDataLog::from_node(Arc::clone(&raft)).with_proposal_timeout(PROPOSAL_TIMEOUT),
        );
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
