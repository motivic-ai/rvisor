#![forbid(unsafe_code)]

//! End-to-end integration tests for `Opcode::DictDebit` (`0x030B`) covering:
//! 1. Full `#2903` tenant billing lifecycle on `rvisor.billing/quotas` (`DictDebit` + `DictGet`).
//! 2. 3-node Raft leader failover + log compaction + `InstallSnapshot` exact-once idempotency.
//! 3. mTLS SPIFFE role enforcement on `rvisor.billing/quotas` (`api` allowed; `autoscaler` and
//!    `worker` refused).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ServerConfig};
use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BoundAddress, CreateOrOpenReq, DEFAULT_DATA_CLIENT_ROLES, DEFAULT_DATA_SVID_SHARD,
    DICT_DEBIT_FLAG_CREATE_IF_MISSING, DICT_DEBIT_FLAG_SATURATING, DataClient,
    DataRaftStateMachine, DataServer, DataServerHandle, DataService, DataServiceConfig,
    DictDebitItem, DictDebitStatus, DurabilityMode, ListenEndpoint, LocalWalDataLog, ManualClock,
    ObjectKind, QuotaAccountValue, RaftDataLog, StatusCode, SystemClock,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, PeerPolicy,
    RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TwoLoopAuthority, build_mtls_client_config,
    build_mtls_server_config, now_unix_secs,
};
use rvisor_protocol::LeaderTerm;

const BILLING_NS: &str = "rvisor.billing";
const QUOTAS_DICT: &str = "quotas";
const TRUST_DOMAIN: &str = "rvisor.test";
const REGION_US: &str = "us-west";

fn temp_dir(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-data-quota-debit-{tag}-"))
        .tempdir()
        .expect("create temp dir")
}

fn debit_item(key: &[u8], amount: i64, floor: i64, debit_id: u128, flags: u8) -> DictDebitItem {
    DictDebitItem {
        account_key: key.to_vec(),
        amount,
        floor,
        debit_id,
        flags,
    }
}

fn read_quota(
    client: &mut DataClient,
    object_id: u64,
    key: &[u8],
    stale_ok: bool,
) -> QuotaAccountValue {
    let items = client
        .dict_get(object_id, &[key], stale_ok)
        .expect("dict_get");
    let raw = items[0]
        .as_ref()
        .expect("quota account key must exist")
        .value
        .as_slice();
    QuotaAccountValue::decode(raw).expect("decode QuotaAccountValue")
}

#[test]
fn tenant_billing_lifecycle_and_dict_get_interop() {
    let dir = temp_dir("lifecycle");
    let wal = Arc::new(
        LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit)
            .expect("open local WAL"),
    );
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            wal,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open DataService"),
    );
    svc.start_serving().expect("start_serving");
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind DataServer")
        .spawn();
    let mut cli = DataClient::connect(srv.bound_addr()).expect("connect DataClient");

    let mut req = CreateOrOpenReq::named(ObjectKind::Dict, BILLING_NS, QUOTAS_DICT);
    req.durable_default = true;
    let obj = cli
        .create_or_open(&req)
        .expect("create rvisor.billing/quotas");

    // 1. Top up 3 tenants in one atomic batch.
    let topup = cli
        .dict_debit(
            obj.object_id,
            &[
                debit_item(b"tenant-a", -100, 0, 1, DICT_DEBIT_FLAG_CREATE_IF_MISSING),
                debit_item(b"tenant-b", -500, 0, 2, DICT_DEBIT_FLAG_CREATE_IF_MISSING),
                debit_item(b"tenant-c", -250, 0, 3, DICT_DEBIT_FLAG_CREATE_IF_MISSING),
            ],
            true,
        )
        .expect("top up 3 tenants");
    assert_eq!(topup.outcomes.len(), 3);
    assert_eq!(topup.outcomes[0].new_balance, 100);
    assert_eq!(topup.outcomes[1].new_balance, 500);
    assert_eq!(topup.outcomes[2].new_balance, 250);

    // 2. Heartbeat flush #1: debit all 3 tenants; tenant-a crosses zero (100 - 140 -> 0).
    let hb1 = cli
        .dict_debit(
            obj.object_id,
            &[
                debit_item(b"tenant-a", 140, 0, 101, DICT_DEBIT_FLAG_SATURATING),
                debit_item(b"tenant-b", 120, 0, 102, DICT_DEBIT_FLAG_SATURATING),
                debit_item(b"tenant-c", 50, 0, 103, DICT_DEBIT_FLAG_SATURATING),
            ],
            true,
        )
        .expect("heartbeat flush #1");
    assert_eq!(hb1.outcomes[0].status, DictDebitStatus::Applied);
    assert!(
        hb1.outcomes[0].crossed_floor,
        "tenant-a must fire one-shot crossed_floor"
    );
    assert!(hb1.outcomes[0].exhausted);
    assert_eq!(hb1.outcomes[0].prev_balance, 100);
    assert_eq!(hb1.outcomes[0].new_balance, 0);
    assert_eq!(hb1.outcomes[0].actual_debited, 100);
    assert_eq!(hb1.outcomes[0].total_debited, 100);

    assert!(!hb1.outcomes[1].crossed_floor);
    assert!(!hb1.outcomes[1].exhausted);
    assert_eq!(hb1.outcomes[1].new_balance, 380);
    assert_eq!(hb1.outcomes[1].total_debited, 120);

    assert!(!hb1.outcomes[2].crossed_floor);
    assert!(!hb1.outcomes[2].exhausted);
    assert_eq!(hb1.outcomes[2].new_balance, 200);
    assert_eq!(hb1.outcomes[2].total_debited, 50);

    // 3. Heartbeat flush #2: subsequent saturating debit on exhausted tenant-a keeps balance at 0,
    //    crossed_floor = false, actual_debited = 0.
    let hb2 = cli
        .dict_debit(
            obj.object_id,
            &[debit_item(
                b"tenant-a",
                30,
                0,
                201,
                DICT_DEBIT_FLAG_SATURATING,
            )],
            true,
        )
        .expect("heartbeat flush #2");
    assert_eq!(hb2.outcomes[0].status, DictDebitStatus::Applied);
    assert!(!hb2.outcomes[0].crossed_floor);
    assert!(hb2.outcomes[0].exhausted);
    assert_eq!(hb2.outcomes[0].new_balance, 0);
    assert_eq!(hb2.outcomes[0].actual_debited, 0);
    assert_eq!(hb2.outcomes[0].total_debited, 100);

    // 4. Top up tenant-a (+80) -> exhausted becomes false.
    let revive = cli
        .dict_debit(
            obj.object_id,
            &[debit_item(b"tenant-a", -80, 0, 301, 0)],
            true,
        )
        .expect("top up tenant-a");
    assert_eq!(revive.outcomes[0].status, DictDebitStatus::Applied);
    assert!(!revive.outcomes[0].crossed_floor);
    assert!(!revive.outcomes[0].exhausted);
    assert_eq!(revive.outcomes[0].prev_balance, 0);
    assert_eq!(revive.outcomes[0].new_balance, 80);
    assert_eq!(revive.outcomes[0].total_debited, 100);

    // 5. Verify DictGet reads the exact canonical 16-byte QuotaAccountValue for every tenant.
    assert_eq!(
        read_quota(&mut cli, obj.object_id, b"tenant-a", false),
        QuotaAccountValue::new(80, 100)
    );
    assert_eq!(
        read_quota(&mut cli, obj.object_id, b"tenant-b", false),
        QuotaAccountValue::new(380, 120)
    );
    assert_eq!(
        read_quota(&mut cli, obj.object_id, b"tenant-c", false),
        QuotaAccountValue::new(200, 50)
    );

    drop(cli);
    srv.shutdown();
}

struct RaftReplica {
    node_id: NodeId,
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    raft_log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    service: Arc<DataService>,
    server: Option<DataServerHandle>,
    client_addr: String,
    raft_addr: SocketAddr,
}

impl RaftReplica {
    fn client(&self) -> DataClient {
        DataClient::connect_str(&self.client_addr).expect("connect replica DataClient")
    }
}

struct MiniRaftCluster {
    replicas: HashMap<NodeId, RaftReplica>,
    clock: Arc<ManualClock>,
    temp_dir: tempfile::TempDir,
}

impl MiniRaftCluster {
    fn start_3node(label: &str) -> Self {
        let temp_dir = temp_dir(label);
        let clock = Arc::new(ManualClock::new(10_000));
        let ids: [NodeId; 3] = [1, 2, 3];

        let mut bounds = Vec::with_capacity(3);
        let mut raft_addrs = Vec::with_capacity(3);
        for &id in &ids {
            let b = BoundRaftNode::bind_ephemeral().expect("bind ephemeral raft port");
            raft_addrs.push((id, b.addr));
            bounds.push(b);
        }
        let cluster_cfg = ClusterConfig::voters_only(raft_addrs);

        let mut nodes = Vec::with_capacity(3);
        for (id, b) in ids.into_iter().zip(bounds) {
            let state_dir = Some(temp_dir.path().join(format!("node-{id}")));
            let mut rcfg =
                RaftConfig::new(id, cluster_cfg.clone(), WalDurability::Fdatasync, state_dir);
            rcfg.heartbeat_interval_ms = 25;
            rcfg.election_timeout_min_ms = 1_000;
            rcfg.election_timeout_max_ms = 2_000;
            rcfg.check_quorum_timeout_ms = 5_000;
            let proposal_timeout = rcfg.default_timeout;
            let raft = Arc::new(
                RaftNode::spawn(rcfg, DataRaftStateMachine::new("us-east", 1), Some(b))
                    .expect("spawn RaftNode"),
            );
            nodes.push((id, raft, proposal_timeout));
        }

        let mut replicas = HashMap::new();
        let mut peer_addrs = HashMap::new();
        for (id, raft, proposal_timeout) in nodes {
            let raft_addr = raft.local_addr();
            let raft_log = Arc::new(
                RaftDataLog::from_node(Arc::clone(&raft)).with_proposal_timeout(proposal_timeout),
            );
            let svc_cfg = DataServiceConfig {
                region_name: "us-east".into(),
                region_id: 1,
                raft_compact_bytes: 0,
                ..DataServiceConfig::default()
            };
            let svc = Arc::new(
                DataService::with_raft_log(
                    svc_cfg,
                    Arc::clone(&raft_log),
                    Arc::new(MemoryStore::new()),
                    Arc::clone(&clock) as Arc<dyn rvisor_infra_data::Clock>,
                )
                .expect("open DataService with RaftDataLog"),
            );
            let server =
                DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
                    .expect("bind DataServer")
                    .spawn();
            let client_addr = server.bound_addr().to_string();
            peer_addrs.insert(id, client_addr.clone());
            replicas.insert(
                id,
                RaftReplica {
                    node_id: id,
                    raft,
                    raft_log,
                    service: svc,
                    server: Some(server),
                    client_addr,
                    raft_addr,
                },
            );
        }

        for r in replicas.values() {
            for (&pid, addr) in &peer_addrs {
                r.raft_log.set_peer_addr(pid, addr.clone());
            }
        }

        let cluster = Self {
            replicas,
            clock,
            temp_dir,
        };
        cluster
            .wait_for_leader(Duration::from_secs(45), None)
            .expect("initial 3-node Raft leader elected");
        cluster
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
            thread::sleep(Duration::from_millis(10));
        }
        None
    }

    fn kill_node(&mut self, id: NodeId) {
        if let Some(rep) = self.replicas.get_mut(&id) {
            if let Some(srv) = rep.server.take() {
                srv.shutdown();
            }
            rep.raft.kill();
        }
    }

    fn spawn_blank_learner(&mut self, new_id: NodeId) -> SocketAddr {
        let bound = BoundRaftNode::bind_ephemeral().expect("bind learner raft port");
        let learner_raft_addr = bound.addr;

        let mut voter_addrs: Vec<(NodeId, SocketAddr)> = self
            .replicas
            .values()
            .filter(|r| !r.raft.is_stopped())
            .map(|r| (r.node_id, r.raft_addr))
            .collect();
        voter_addrs.sort_unstable_by_key(|&(id, _)| id);
        let mut init_cfg = ClusterConfig::voters_only(voter_addrs);
        init_cfg.learners.push(new_id);
        init_cfg.addrs.push((new_id, learner_raft_addr));

        let state_dir = Some(self.temp_dir.path().join(format!("node-{new_id}")));
        let mut rcfg = RaftConfig::new(new_id, init_cfg, WalDurability::Fdatasync, state_dir);
        rcfg.heartbeat_interval_ms = 25;
        rcfg.election_timeout_min_ms = 1_000;
        rcfg.election_timeout_max_ms = 2_000;
        rcfg.check_quorum_timeout_ms = 5_000;
        let proposal_timeout = rcfg.default_timeout;
        let raft = Arc::new(
            RaftNode::spawn(rcfg, DataRaftStateMachine::new("us-east", 1), Some(bound))
                .expect("spawn learner RaftNode"),
        );
        let raft_log = Arc::new(
            RaftDataLog::from_node(Arc::clone(&raft)).with_proposal_timeout(proposal_timeout),
        );
        let svc_cfg = DataServiceConfig {
            region_name: "us-east".into(),
            region_id: 1,
            raft_compact_bytes: 0,
            ..DataServiceConfig::default()
        };
        let svc = Arc::new(
            DataService::with_raft_log(
                svc_cfg,
                Arc::clone(&raft_log),
                Arc::new(MemoryStore::new()),
                Arc::clone(&self.clock) as Arc<dyn rvisor_infra_data::Clock>,
            )
            .expect("open learner DataService"),
        );
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
            .expect("bind learner DataServer")
            .spawn();
        let client_addr = server.bound_addr().to_string();
        self.replicas.insert(
            new_id,
            RaftReplica {
                node_id: new_id,
                raft,
                raft_log,
                service: svc,
                server: Some(server),
                client_addr,
                raft_addr: learner_raft_addr,
            },
        );
        learner_raft_addr
    }
}

impl Drop for MiniRaftCluster {
    fn drop(&mut self) {
        for rep in self.replicas.values_mut() {
            if let Some(srv) = rep.server.take() {
                srv.shutdown();
            }
            rep.raft.shutdown();
        }
    }
}

#[test]
fn raft_failover_and_snapshot_preserve_debit_idempotency() {
    let mut cluster = MiniRaftCluster::start_3node("failover-dedup");
    let leader1 = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("leader1 elected");

    let mut cli1 = cluster.replicas[&leader1].client();
    let mut req = CreateOrOpenReq::named(ObjectKind::Dict, BILLING_NS, QUOTAS_DICT);
    req.durable_default = true;
    let obj = cli1.create_or_open(&req).expect("create quotas dict");

    // Seed tenant-a with 1000 credits, then debit 250 with explicit debit_id.
    let debit_id: u128 = 0xDEAD_BEEF_CAFE_0001;
    let batch = vec![debit_item(
        b"tenant-a",
        250,
        0,
        debit_id,
        DICT_DEBIT_FLAG_SATURATING,
    )];

    cli1.dict_debit(
        obj.object_id,
        &[debit_item(
            b"tenant-a",
            -1000,
            0,
            1,
            DICT_DEBIT_FLAG_CREATE_IF_MISSING,
        )],
        true,
    )
    .expect("seed balance");

    let first = cli1
        .dict_debit(obj.object_id, &batch, true)
        .expect("initial debit on leader1");
    assert_eq!(first.outcomes[0].status, DictDebitStatus::Applied);
    assert!(!first.outcomes[0].deduplicated);
    assert_eq!(first.outcomes[0].new_balance, 750);
    assert_eq!(first.outcomes[0].total_debited, 250);
    drop(cli1);

    // Kill leader1 and wait for a new leader among the remaining 2 voters.
    cluster.kill_node(leader1);
    let leader2 = cluster
        .wait_for_leader(Duration::from_secs(30), Some(leader1))
        .expect("leader2 elected after leader1 killed");

    // Retry the EXACT same debit_id batch on leader2 -> MUST deduplicate with zero double-charge!
    let mut cli2 = cluster.replicas[&leader2].client();
    let retry_failover = cli2
        .dict_debit(obj.object_id, &batch, true)
        .expect("retry debit on leader2");
    assert_eq!(retry_failover.outcomes[0].status, DictDebitStatus::Applied);
    assert!(
        retry_failover.outcomes[0].deduplicated,
        "retry after leader failover must be deduplicated"
    );
    assert_eq!(retry_failover.outcomes[0].new_balance, 750);
    assert_eq!(retry_failover.outcomes[0].total_debited, 250);
    assert_eq!(
        read_quota(&mut cli2, obj.object_id, b"tenant-a", false),
        QuotaAccountValue::new(750, 250)
    );

    // Compact Raft log on leader2 into an RVDS v5 snapshot.
    let compact_target = cluster.replicas[&leader2].raft.applied_index();
    cluster.replicas[&leader2]
        .raft_log
        .inner()
        .compact_up_to(compact_target)
        .expect("compact Raft log on leader2");
    let snap_idx = cluster.replicas[&leader2].raft.snapshot_index();
    assert!(snap_idx >= compact_target);

    // Add a blank learner (node 4) so it MUST catch up via Raft InstallSnapshot of the RVDS v5
    // snapshot containing `debit_dedup`.
    let learner_addr = cluster.spawn_blank_learner(4);
    cluster.replicas[&leader2]
        .raft_log
        .add_learner(4, learner_addr)
        .expect("add learner 4");

    let deadline = Instant::now() + Duration::from_secs(30);
    while cluster.replicas[&4].raft.snapshot_index() < compact_target {
        assert!(
            Instant::now() < deadline,
            "learner 4 did not install snapshot up to {compact_target}"
        );
        thread::sleep(Duration::from_millis(20));
    }

    // Learner 4 serves the exact account value after InstallSnapshot.
    let mut cli4 = cluster.replicas[&4].client();
    assert_eq!(
        read_quota(&mut cli4, obj.object_id, b"tenant-a", true),
        QuotaAccountValue::new(750, 250)
    );
    drop(cli4);

    // Export RVDS v5 snapshot from learner 4 (which received it via InstallSnapshot), restore into
    // a fresh standalone DataService, and retry the exact same debit_id -> STILL deduplicated!
    let snap_bytes = cluster.replicas[&4]
        .service
        .encode_snapshot(snap_idx, LeaderTerm(1))
        .expect("encode snapshot from learner 4");
    let restored_svc = Arc::new(DataService::in_memory());
    restored_svc
        .restore_snapshot(&snap_bytes)
        .expect("restore RVDS v5 snapshot");
    let restored_srv = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::clone(&restored_svc),
    )
    .expect("bind restored DataServer")
    .spawn();
    let mut rcli = DataClient::connect(restored_srv.bound_addr()).expect("connect restored");
    let retry_snap = rcli
        .dict_debit(obj.object_id, &batch, false)
        .expect("retry debit after snapshot restore");
    assert_eq!(retry_snap.outcomes[0].status, DictDebitStatus::Applied);
    assert!(
        retry_snap.outcomes[0].deduplicated,
        "retry after snapshot restore / InstallSnapshot must still be deduplicated"
    );
    assert_eq!(retry_snap.outcomes[0].new_balance, 750);
    assert_eq!(retry_snap.outcomes[0].total_debited, 250);

    drop(rcli);
    restored_srv.shutdown();
    drop(cli2);
}

fn new_authority() -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now_unix_secs(),
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("TwoLoopAuthority::new")
}

fn make_server_cfg(authority: &TwoLoopAuthority, role: &SvidRole) -> Arc<ServerConfig> {
    let svid = SvidId::from_role(TRUST_DOMAIN, role).expect("server svid");
    let leaf = authority
        .issue_leaf(&svid, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
        .expect("issue server leaf");
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("resolver"));
    build_mtls_server_config(
        resolver,
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, DEFAULT_DATA_CLIENT_ROLES),
    )
    .expect("build_mtls_server_config")
}

fn make_client_cfg(authority: &TwoLoopAuthority, role: &SvidRole) -> Arc<ClientConfig> {
    let svid = SvidId::from_role(TRUST_DOMAIN, role).expect("client svid");
    let leaf = authority
        .issue_leaf(&svid, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
        .expect("issue client leaf");
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("resolver"));
    build_mtls_client_config(
        resolver,
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, [SvidRoleKind::Log]),
    )
    .expect("build_mtls_client_config")
}

#[test]
fn mtls_role_enforcement_on_billing_quotas_dict_debit() {
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-1"),
    );
    let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-1"));
    let auto_cfg = make_client_cfg(&authority, &SvidRole::autoscaler(REGION_US, "as-1"));
    let worker_cfg = make_client_cfg(&authority, &SvidRole::worker(REGION_US, "w-1"));

    let svc = Arc::new(DataService::in_memory());
    let handle = DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&svc), srv_cfg)
        .expect("bind_tcp_tls")
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .spawn();
    let addr = match handle.bound_addr() {
        BoundAddress::Tcp(sa) => *sa,
        #[cfg(unix)]
        BoundAddress::Unix(p) => panic!("expected TCP addr, got {}", p.display()),
    };

    let mut api = DataClient::connect_tcp_tls_default_name(addr, api_cfg).expect("connect api");
    let mut autoscaler =
        DataClient::connect_tcp_tls_default_name(addr, auto_cfg).expect("connect autoscaler");
    let mut worker =
        DataClient::connect_tcp_tls_default_name(addr, worker_cfg).expect("connect worker");

    // `api` creates `rvisor.billing/quotas` and executes DictDebit.
    let obj = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            BILLING_NS,
            QUOTAS_DICT,
        ))
        .expect("api create rvisor.billing/quotas");
    let res = api
        .dict_debit(
            obj.object_id,
            &[debit_item(
                b"tenant-x",
                -500,
                0,
                1,
                DICT_DEBIT_FLAG_CREATE_IF_MISSING,
            )],
            false,
        )
        .expect("api allowed to run DictDebit");
    assert_eq!(res.outcomes[0].new_balance, 500);

    // `autoscaler` can read `rvisor.billing/quotas`, but MUST be refused DictDebit!
    assert_eq!(
        read_quota(&mut autoscaler, obj.object_id, b"tenant-x", false),
        QuotaAccountValue::new(500, 0)
    );
    let auto_err = autoscaler
        .dict_debit(
            obj.object_id,
            &[debit_item(b"tenant-x", 10, 0, 2, 0)],
            false,
        )
        .expect_err("autoscaler must be refused DictDebit on reserved namespace");
    assert_eq!(auto_err.status_code(), StatusCode::Unauthorized);
    assert!(auto_err.to_string().contains("autoscaler"));

    // `worker` MUST be refused DictDebit on `rvisor.billing/quotas` (WIRE_PROTOCOL section 10:
    // roles with no read access to `rvisor.*` receive `NotFound` to prevent object-ID probing).
    let worker_err = worker
        .dict_debit(
            obj.object_id,
            &[debit_item(b"tenant-x", 10, 0, 3, 0)],
            false,
        )
        .expect_err("worker must be refused DictDebit on reserved namespace");
    assert_eq!(worker_err.status_code(), StatusCode::NotFound);

    // Balance remains untouched at 500.
    assert_eq!(
        read_quota(&mut api, obj.object_id, b"tenant-x", false),
        QuotaAccountValue::new(500, 0)
    );

    drop(api);
    drop(autoscaler);
    drop(worker);
    handle.shutdown();
}
