#![forbid(unsafe_code)]

//! End-to-end integration tests for `Opcode::DictChanges` (`0x030A`) and replicated deterministic
//! `Dict` `epoch` (#1555):
//! - Two API-front clients watching the same `rvisor.control` dict on a 3-node Raft cluster
//! - Identical `(epoch, version)` across clients and across leader-kill failover
//! - Immediate long-poll wakeup on `DictPut`, `DictDelete`, `DictCas`, `DictTx`
//! - Exact pagination with `after_key`, and `reset_required` on `DictClear` & change-log wrap
//! - `CancelStream` wakeup on a parked `DictChanges` stream
//! - mTLS role enforcement (`api` write+watch, `autoscaler` watch-only, `worker` refused)

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ServerConfig};
use rvisor_blob::{LocalDirStore, MemoryStore};
use rvisor_infra_data::{
    BinReader, BinWriter, BoundAddress, CreateOrOpenReq, DEFAULT_DATA_CLIENT_ROLES,
    DEFAULT_DATA_SVID_SHARD, DEFAULT_MAX_DICT_CHANGE_LOG, DICT_DEBIT_FLAG_CREATE_IF_MISSING,
    DICT_DEBIT_FLAG_SATURATING, DataClient, DataError, DataRaftStateMachine, DataServer,
    DataServerHandle, DataService, DataServiceConfig, DictDebitItem, DictDebitStatus, DictTxWrite,
    DurabilityMode, KeyRing, ListenEndpoint, LocalWalDataLog, ManualClock, MasterKey,
    OBJ_FLAG_ENCRYPTED, ObjectKind, Opcode, QuotaAccountValue, RaftDataLog, StatusCode,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, PeerPolicy,
    RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TwoLoopAuthority, build_mtls_client_config,
    build_mtls_server_config, now_unix_secs,
};

const TRUST_DOMAIN: &str = "rvisor.test";
const REGION: &str = "us-west";
const RESERVED_NS: &str = "rvisor.control";

struct RaftReplica {
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    raft_log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    server: Option<DataServerHandle>,
    client_addr: String,
}

impl RaftReplica {
    fn client(&self) -> DataClient {
        DataClient::connect_str(&self.client_addr).expect("connect DataClient")
    }
}

struct RaftCluster {
    replicas: HashMap<NodeId, RaftReplica>,
    _clock: Arc<ManualClock>,
    _tmp: tempfile::TempDir,
}

impl RaftCluster {
    fn start(label: &str) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix(&format!("rvisor-data-dict-changes-{label}-"))
            .tempdir()
            .expect("tempdir");
        let clock = Arc::new(ManualClock::new(100_000));
        let ids: [NodeId; 3] = [1, 2, 3];

        let mut bounds = Vec::with_capacity(3);
        let mut raft_addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
        for &id in &ids {
            let b = BoundRaftNode::bind_ephemeral().expect("bind ephemeral raft");
            raft_addrs.push((id, b.addr));
            bounds.push(b);
        }
        let cluster_cfg = ClusterConfig::voters_only(raft_addrs);

        let mut nodes = Vec::with_capacity(3);
        for (id, b) in ids.into_iter().zip(bounds) {
            let mut rcfg = RaftConfig::new(id, cluster_cfg.clone(), WalDurability::InMemory, None);
            rcfg.heartbeat_interval_ms = 25;
            rcfg.election_timeout_min_ms = 250;
            rcfg.election_timeout_max_ms = 500;
            rcfg.check_quorum_timeout_ms = 5_000;
            let timeout = rcfg.default_timeout;
            let node = Arc::new(
                RaftNode::spawn(rcfg, DataRaftStateMachine::new(REGION, 1), Some(b))
                    .expect("spawn RaftNode"),
            );
            nodes.push((id, node, timeout));
        }

        let mut replicas = HashMap::new();
        let mut peer_addrs = HashMap::new();
        for (id, raft, timeout) in nodes {
            let raft_log =
                Arc::new(RaftDataLog::from_node(Arc::clone(&raft)).with_proposal_timeout(timeout));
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
                    Arc::clone(&clock) as Arc<dyn rvisor_infra_data::Clock>,
                )
                .expect("DataService::with_raft_log"),
            );
            let server =
                DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
                    .expect("bind DataServer")
                    .with_reaper(true)
                    .spawn();
            let client_addr = server.bound_addr().to_string();
            peer_addrs.insert(id, client_addr.clone());
            replicas.insert(
                id,
                RaftReplica {
                    raft,
                    raft_log,
                    server: Some(server),
                    client_addr,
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
            _clock: clock,
            _tmp: tmp,
        };
        cluster
            .wait_for_leader(Duration::from_secs(30), None)
            .expect("initial leader elected");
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
}

impl Drop for RaftCluster {
    fn drop(&mut self) {
        for r in self.replicas.values_mut() {
            if let Some(srv) = r.server.take() {
                srv.shutdown();
            }
            r.raft.kill();
        }
    }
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

fn tcp_addr(bound: &BoundAddress) -> SocketAddr {
    match bound {
        BoundAddress::Tcp(sa) => *sa,
        #[cfg(unix)]
        BoundAddress::Unix(p) => panic!("expected TCP addr, got {}", p.display()),
    }
}

#[test]
fn raft_dict_changes_watch_wakeups_pagination_reset_and_failover() {
    let mut cluster = RaftCluster::start("watch-failover");
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("leader");
    let leader_addr = cluster.replicas[&leader_id].client_addr.clone();

    let mut api1 = cluster.replicas[&leader_id].client();
    let mut api2 = cluster.replicas[&leader_id].client();

    let dict = api1
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            RESERVED_NS,
            "directory",
        ))
        .expect("create directory dict");
    let oid = dict.object_id;

    // Both API fronts observe the exact same non-zero (epoch, version) on initial watch.
    let w1 = api1
        .dict_changes(oid, 0, b"", 50, 0, false)
        .expect("api1 initial watch");
    let w2 = api2
        .dict_changes(oid, 0, b"", 50, 0, false)
        .expect("api2 initial watch");
    assert_ne!(w1.epoch, 0);
    assert_eq!(w1.epoch, w2.epoch);
    assert_eq!(w1.current_version, 0);
    assert_eq!(w2.current_version, 0);
    assert!(!w1.reset_required);
    assert!(w1.done);
    let epoch = w1.epoch;

    // 1. Long-poll wakeups on DictPut, DictCas, DictTx, and DictDelete.
    let addr_put = leader_addr.clone();
    let t0 = Instant::now();
    let watcher = thread::spawn(move || {
        let mut c = DataClient::connect_str(&addr_put).expect("watcher connect");
        c.dict_changes(oid, 0, b"", 50, 10_000, false)
    });
    thread::sleep(Duration::from_millis(20));
    let (v1, _) = api1
        .dict_put(oid, &[(&b"svc/a"[..], &b"10.0.0.1"[..])], true)
        .expect("put");
    let resp = watcher.join().unwrap().expect("watch after put");
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "DictPut must wake parked DictChanges promptly"
    );
    assert_eq!(resp.epoch, epoch);
    assert_eq!(resp.current_version, v1);
    assert_eq!(resp.entries.len(), 1);
    assert_eq!(resp.entries[0].key, b"svc/a");
    assert!(!resp.entries[0].deleted);
    assert_eq!(
        resp.entries[0].value.as_deref(),
        Some(b"10.0.0.1".as_slice())
    );

    // DictCas wakeup.
    let addr_cas = leader_addr.clone();
    let watcher = thread::spawn(move || {
        let mut c = DataClient::connect_str(&addr_cas).expect("watcher connect");
        c.dict_changes(oid, v1, b"", 50, 10_000, false)
    });
    thread::sleep(Duration::from_millis(20));
    let cas = api1
        .dict_cas(oid, b"svc/a", Some(b"10.0.0.1"), Some(b"10.0.0.2"), true)
        .expect("cas");
    assert!(cas.swapped);
    let v2 = cas.version;
    let resp = watcher.join().unwrap().expect("watch after cas");
    assert_eq!(resp.entries.len(), 1);
    assert_eq!(resp.entries[0].key, b"svc/a");
    assert_eq!(resp.entries[0].version, v2);
    assert_eq!(
        resp.entries[0].value.as_deref(),
        Some(b"10.0.0.2".as_slice())
    );

    // DictTx wakeup.
    let addr_tx = leader_addr.clone();
    let watcher = thread::spawn(move || {
        let mut c = DataClient::connect_str(&addr_tx).expect("watcher connect");
        c.dict_changes(oid, v2, b"", 50, 10_000, false)
    });
    thread::sleep(Duration::from_millis(20));
    let (committed, v3) = api1
        .dict_tx(
            oid,
            &[(b"svc/a", v2)],
            &[
                DictTxWrite::Put {
                    key: b"svc/b".to_vec(),
                    value: b"10.0.0.3".to_vec(),
                },
                DictTxWrite::Put {
                    key: b"svc/c".to_vec(),
                    value: b"10.0.0.4".to_vec(),
                },
            ],
            true,
        )
        .expect("tx");
    assert!(committed);
    let resp = watcher.join().unwrap().expect("watch after tx");
    assert_eq!(resp.current_version, v3);
    assert_eq!(resp.entries.len(), 2);
    assert_eq!(resp.entries[0].key, b"svc/b");
    assert_eq!(resp.entries[1].key, b"svc/c");

    // DictDelete wakeup.
    let addr_del = leader_addr.clone();
    let watcher = thread::spawn(move || {
        let mut c = DataClient::connect_str(&addr_del).expect("watcher connect");
        c.dict_changes(oid, v3, b"", 50, 10_000, false)
    });
    thread::sleep(Duration::from_millis(20));
    let (deleted, v4) = api1.dict_delete(oid, &[b"svc/c"], true).expect("delete");
    assert_eq!(deleted, 1);
    let resp = watcher.join().unwrap().expect("watch after delete");
    assert_eq!(resp.entries.len(), 1);
    assert_eq!(resp.entries[0].key, b"svc/c");
    assert!(resp.entries[0].deleted);
    assert_eq!(resp.entries[0].value, None);

    // 2. Pagination with `after_key` across a multi-key batch.
    let batch: Vec<(Vec<u8>, Vec<u8>)> = (0..5)
        .map(|i| {
            (
                format!("page/k{i}").into_bytes(),
                format!("v{i}").into_bytes(),
            )
        })
        .collect();
    let (v5, _) = api1.dict_put(oid, &batch, true).expect("batch put");
    let mut collected = Vec::new();
    let mut after_ver = v4;
    let mut after_key = Vec::new();
    loop {
        let page = api2
            .dict_changes(oid, after_ver, &after_key, 2, 0, false)
            .expect("paginated changes");
        assert!(!page.reset_required);
        assert_eq!(page.epoch, epoch);
        assert_eq!(page.current_version, v5);
        for e in &page.entries {
            collected.push(e.key.clone());
        }
        if page.done {
            break;
        }
        let last = page.entries.last().expect("non-empty page");
        after_ver = last.version;
        after_key = last.key.clone();
    }
    assert_eq!(
        collected,
        vec![
            b"page/k0".to_vec(),
            b"page/k1".to_vec(),
            b"page/k2".to_vec(),
            b"page/k3".to_vec(),
            b"page/k4".to_vec(),
        ]
    );

    // 3. `DictClear` sets `reset_required = true` for watchers behind the clear version.
    let (_, clear_ver) = api1.dict_clear(oid, true).expect("clear");
    let reset_resp = api2
        .dict_changes(oid, v5, b"", 50, 0, false)
        .expect("changes after clear");
    assert!(reset_resp.reset_required);
    assert_eq!(reset_resp.epoch, epoch);
    assert_eq!(reset_resp.current_version, clear_ver);
    assert!(reset_resp.entries.is_empty());

    // 4. Write a key after clear, then kill the leader and verify new leader preserves (epoch, version)!
    let (after_clear_ver, _) = api1
        .dict_put(oid, &[(&b"survive"[..], &b"yes"[..])], true)
        .expect("put survive");

    drop(api1);
    drop(api2);
    cluster.kill_node(leader_id);
    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(30), Some(leader_id))
        .expect("new leader after kill");
    let mut new_api = cluster.replicas[&new_leader].client();
    let after_failover = new_api
        .dict_changes(oid, after_clear_ver, b"", 50, 0, false)
        .expect("watch on new leader");
    assert_eq!(
        after_failover.epoch, epoch,
        "replicated Dict epoch must be identical across leader failover"
    );
    assert_eq!(after_failover.current_version, after_clear_ver);
    assert!(!after_failover.reset_required);
}

#[test]
fn dict_changes_wrap_triggers_reset_required_and_cancel_stream_wakes_waiter() {
    let svc = Arc::new(DataService::in_memory());
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind")
        .spawn();
    let addr = server.bound_addr().clone();
    let mut client = DataClient::connect(&addr).expect("connect");

    let oid = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "app",
            "wrap-dict",
        ))
        .expect("create")
        .object_id;

    // Activate change log at version 0.
    let init = client
        .dict_changes(oid, 0, b"", 50, 0, false)
        .expect("init");
    assert!(!init.reset_required);

    // Overflow DEFAULT_MAX_DICT_CHANGE_LOG (4096) with distinct keys across multiple versions.
    let batch_size = 500usize;
    let total_keys = DEFAULT_MAX_DICT_CHANGE_LOG + 600;
    let mut idx = 0usize;
    while idx < total_keys {
        let end = (idx + batch_size).min(total_keys);
        let pairs: Vec<(Vec<u8>, Vec<u8>)> = (idx..end)
            .map(|i| (format!("k-{i:05}").into_bytes(), b"x".to_vec()))
            .collect();
        client.dict_put(oid, &pairs, false).expect("batch put");
        idx = end;
    }

    // Watching from version 0 must now report reset_required = true (no silent gaps).
    let wrapped = client
        .dict_changes(oid, 0, b"", 50, 0, false)
        .expect("wrapped watch");
    assert!(wrapped.reset_required);
    assert!(wrapped.entries.is_empty());
    let cur_ver = wrapped.current_version;

    // CancelStream wakes a parked DictChanges stream on the same conn_id (and ignores other conns).
    let mut watch_req = BinWriter::new();
    watch_req.write_u64(oid);
    watch_req.write_u64(cur_ver);
    watch_req.write_bytes(b"");
    watch_req.write_u32(50);
    watch_req.write_u32(15_000);
    let watch_payload = watch_req.into_vec();

    let svc_bg = Arc::clone(&svc);
    let waiter = thread::spawn(move || {
        let mut out = BinWriter::new();
        svc_bg
            .dispatch_frame_for_conn(100, Opcode::DictChanges, 0, 42, watch_payload, &mut out)
            .0
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while svc.inflight_streams_with_id(42) == 0 {
        assert!(Instant::now() < deadline, "DictChanges never parked");
        thread::sleep(Duration::from_millis(2));
    }

    // Wrong conn_id must not cancel conn 100's stream 42.
    let mut cancel_req = BinWriter::new();
    cancel_req.write_u64(42);
    let mut cancel_out = BinWriter::new();
    let (res_other, _) = svc.dispatch_frame_for_conn(
        200,
        Opcode::CancelStream,
        0,
        43,
        cancel_req.as_slice().to_vec(),
        &mut cancel_out,
    );
    res_other.expect("CancelStream on other conn");
    let mut r_other = BinReader::new(cancel_out.as_slice());
    assert!(!r_other.read_bool_u8("cancelled").unwrap());

    // Same conn_id cancels stream 42 immediately.
    let t_cancel = Instant::now();
    cancel_out.clear();
    let (res_same, _) = svc.dispatch_frame_for_conn(
        100,
        Opcode::CancelStream,
        0,
        43,
        cancel_req.into_vec(),
        &mut cancel_out,
    );
    res_same.expect("CancelStream on matching conn");
    let mut r_same = BinReader::new(cancel_out.as_slice());
    assert!(r_same.read_bool_u8("cancelled").unwrap());

    let err = waiter
        .join()
        .expect("waiter thread")
        .expect_err("parked DictChanges must return Cancelled");
    assert_eq!(err.status_code(), StatusCode::Cancelled);
    assert!(t_cancel.elapsed() < Duration::from_secs(2));

    server.shutdown();
}

#[test]
fn mtls_dict_changes_enforces_reserved_namespace_roles() {
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, "node-1"),
    );
    let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION, "api-1"));
    let auto_cfg = make_client_cfg(&authority, &SvidRole::autoscaler(REGION, "as-1"));
    let worker_cfg = make_client_cfg(&authority, &SvidRole::worker(REGION, "w-1"));

    let svc = Arc::new(DataService::in_memory());
    let handle = DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&svc), srv_cfg)
        .expect("bind_tcp_tls")
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .spawn();
    let addr = tcp_addr(handle.bound_addr());

    let mut api = DataClient::connect_tcp_tls_default_name(addr, api_cfg).expect("connect api");
    let mut autoscaler =
        DataClient::connect_tcp_tls_default_name(addr, auto_cfg).expect("connect autoscaler");
    let mut worker =
        DataClient::connect_tcp_tls_default_name(addr, worker_cfg).expect("connect worker");

    let oid = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            RESERVED_NS,
            "control-dir",
        ))
        .expect("api create")
        .object_id;

    // api can write and watch.
    let init = api
        .dict_changes(oid, 0, b"", 50, 0, false)
        .expect("api watch");
    let (v1, _) = api
        .dict_put(oid, &[(&b"k"[..], &b"v"[..])], false)
        .expect("api put");
    let api_seen = api
        .dict_changes(oid, init.current_version, b"", 50, 0, false)
        .expect("api watch delta");
    assert_eq!(api_seen.entries.len(), 1);
    assert_eq!(api_seen.current_version, v1);

    // autoscaler can watch (read-only), cannot write.
    let auto_seen = autoscaler
        .dict_changes(oid, 0, b"", 50, 0, false)
        .expect("autoscaler watch");
    assert_eq!(auto_seen.epoch, init.epoch);
    assert_eq!(auto_seen.entries.len(), 1);
    let err = autoscaler
        .dict_put(oid, &[(&b"k"[..], &b"no"[..])], false)
        .expect_err("autoscaler must be refused DictPut");
    assert_eq!(err.status_code(), StatusCode::Unauthorized);

    // worker is refused DictChanges on rvisor.* (hides existence via NotFound).
    let err = worker
        .dict_changes(oid, 0, b"", 50, 0, false)
        .expect_err("worker must be refused DictChanges on reserved namespace");
    assert!(
        matches!(err, DataError::NotFound(_) | DataError::Unauthorized(_)),
        "expected NotFound/Unauthorized for worker, got {err:?}"
    );

    handle.shutdown();
}

#[test]
fn dict_changes_wakes_on_dict_debit_zero_crossing() {
    let svc = Arc::new(DataService::in_memory());
    let handle = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind server")
        .spawn();
    let addr = handle.bound_addr().clone();

    let mut writer = DataClient::connect(&addr).expect("connect writer");
    let mut watcher = DataClient::connect(&addr).expect("connect watcher");

    let mut create = CreateOrOpenReq::named(ObjectKind::Dict, "rvisor.billing", "quotas");
    create.durable_default = true;
    let oid = writer
        .create_or_open(&create)
        .expect("create quotas dict")
        .object_id;

    // Seed tenant-a with balance 100 via DictDebit credit.
    let seed_resp = writer
        .dict_debit(
            oid,
            &[DictDebitItem {
                account_key: b"tenant-a".to_vec(),
                amount: -100,
                floor: 0,
                debit_id: 1,
                flags: DICT_DEBIT_FLAG_CREATE_IF_MISSING,
            }],
            true,
        )
        .expect("seed balance");
    assert_eq!(seed_resp.outcomes[0].status, DictDebitStatus::Applied);
    assert_eq!(seed_resp.outcomes[0].new_balance, 100);

    // Activate change log at current version.
    let init = watcher
        .dict_changes(oid, 0, b"", 50, 0, false)
        .expect("init changes");
    assert!(init.reset_required);
    let watch_ver = init.current_version;

    // Park watcher waiting for the next mutation.
    let watcher_handle = thread::spawn(move || {
        let start = Instant::now();
        let resp = watcher
            .dict_changes(oid, watch_ver, b"", 50, 5_000, false)
            .expect("parked DictChanges");
        (resp, start.elapsed())
    });

    thread::sleep(Duration::from_millis(50));

    // Debit tenant-a across zero with SATURATING.
    let debit_resp = writer
        .dict_debit(
            oid,
            &[DictDebitItem {
                account_key: b"tenant-a".to_vec(),
                amount: 150,
                floor: 0,
                debit_id: 2,
                flags: DICT_DEBIT_FLAG_SATURATING,
            }],
            true,
        )
        .expect("debit across zero");
    assert_eq!(debit_resp.outcomes.len(), 1);
    let outcome = debit_resp.outcomes[0];
    assert_eq!(outcome.status, DictDebitStatus::Applied);
    assert!(outcome.crossed_floor);
    assert!(outcome.exhausted);
    assert_eq!(outcome.prev_balance, 100);
    assert_eq!(outcome.new_balance, 0);
    assert_eq!(outcome.actual_debited, 100);
    assert_eq!(outcome.total_debited, 100);

    let (changes, elapsed) = watcher_handle.join().expect("watcher thread join");
    assert!(
        elapsed < Duration::from_secs(2),
        "expected immediate wakeup on DictDebit, took {elapsed:?}"
    );
    assert!(!changes.reset_required);
    assert!(changes.done);
    assert_eq!(changes.current_version, debit_resp.version);
    assert_eq!(changes.entries.len(), 1);
    let entry = &changes.entries[0];
    assert_eq!(entry.key, b"tenant-a");
    assert!(!entry.deleted);
    let acct = QuotaAccountValue::decode(entry.value.as_deref().expect("live value"))
        .expect("decode QuotaAccountValue");
    assert_eq!(acct, QuotaAccountValue::new(0, 100));

    handle.shutdown();
}

fn assert_no_plaintext_on_disk(root: &Path, needles: &[&[u8]]) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                let bytes = fs::read(&path).unwrap_or_default();
                for &needle in needles {
                    assert!(
                        !bytes.windows(needle.len()).any(|w| w == needle),
                        "plaintext secret {:?} leaked on disk in {}",
                        String::from_utf8_lossy(needle),
                        path.display()
                    );
                }
            }
        }
    }
}

#[test]
fn dict_changes_and_ttl_work_with_encrypted_dict() {
    let tmp = tempfile::Builder::new()
        .prefix("rvisor-data-enc-changes-ttl-")
        .tempdir()
        .expect("tempdir");
    let wal_dir = tmp.path().join("wal");
    let blob_dir = tmp.path().join("blobs");
    let log = Arc::new(
        LocalWalDataLog::open(&wal_dir, DurabilityMode::WalFdatasyncGroupCommit).expect("open wal"),
    );
    let blobs = Arc::new(LocalDirStore::open(&blob_dir).expect("open blob store"));
    let clock = Arc::new(ManualClock::new(1_000_000));

    let mut keys = BTreeMap::new();
    keys.insert(1u32, MasterKey::new([0x42u8; 32]));
    let ring = KeyRing::new(1, keys).expect("create keyring");

    let cfg = DataServiceConfig {
        encryption_key_ring: Some(Arc::new(RwLock::new(ring))),
        ..DataServiceConfig::default()
    };
    let svc = Arc::new(
        DataService::open(
            cfg,
            log,
            blobs,
            Arc::clone(&clock) as Arc<dyn rvisor_infra_data::Clock>,
        )
        .expect("open service"),
    );
    svc.start_serving().expect("start serving");

    let handle = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind server")
        .with_reaper(false)
        .spawn();
    let addr = handle.bound_addr().clone();

    let mut writer = DataClient::connect(&addr).expect("connect writer");
    let mut watcher = DataClient::connect(&addr).expect("connect watcher");

    let mut create = CreateOrOpenReq::named(ObjectKind::Dict, "rvisor.secrets", "api-keys");
    create.durable_default = true;
    create.ttl_ms = 5_000;
    create.obj_flags = OBJ_FLAG_ENCRYPTED;
    let oid = writer
        .create_or_open(&create)
        .expect("create encrypted ttl dict")
        .object_id;

    let init = watcher
        .dict_changes(oid, 0, b"", 50, 0, false)
        .expect("activate change log");
    let watch_ver = init.current_version;

    // Park watcher waiting for encrypted DictPut.
    let watcher_handle = thread::spawn(move || {
        let start = Instant::now();
        let resp = watcher
            .dict_changes(oid, watch_ver, b"", 50, 5_000, false)
            .expect("parked encrypted DictChanges");
        (watcher, resp, start.elapsed())
    });

    thread::sleep(Duration::from_millis(50));

    let secret_v1 = b"sk-live-secret-plaintext-11111";
    let (v1, written) = writer
        .dict_put(oid, &[(&b"openai"[..], &secret_v1[..])], true)
        .expect("encrypted DictPut");
    assert_eq!(written, 1);

    let (mut watcher, changes1, elapsed) = watcher_handle.join().expect("watcher join");
    assert!(
        elapsed < Duration::from_secs(2),
        "expected immediate wakeup on encrypted DictPut, took {elapsed:?}"
    );
    assert!(!changes1.reset_required);
    assert_eq!(changes1.current_version, v1);
    assert_eq!(changes1.entries.len(), 1);
    assert_eq!(changes1.entries[0].key, b"openai");
    assert!(!changes1.entries[0].deleted);
    assert_eq!(
        changes1.entries[0].value.as_deref(),
        Some(&secret_v1[..]),
        "DictChanges must unseal live values on encrypted dicts"
    );

    // Durable DictCas updates encrypted secret and emits decrypted change.
    let secret_v2 = b"sk-live-rotated-plaintext-22222";
    let cas1 = writer
        .dict_cas(oid, b"openai", Some(secret_v1), Some(secret_v2), true)
        .expect("encrypted DictCas");
    assert!(cas1.swapped);
    assert_eq!(cas1.current.as_deref(), Some(&secret_v2[..]));

    let changes2 = watcher
        .dict_changes(oid, v1, b"", 50, 0, false)
        .expect("DictChanges after CAS");
    assert_eq!(changes2.entries.len(), 1);
    assert_eq!(changes2.entries[0].value.as_deref(), Some(&secret_v2[..]));

    // Zero plaintext on disk across WAL and blob store.
    assert_no_plaintext_on_disk(tmp.path(), &[secret_v1, secret_v2]);

    // DictDebit is refused on encrypted dicts with InvalidArgument.
    let debit_err = writer
        .dict_debit(
            oid,
            &[DictDebitItem {
                account_key: b"openai".to_vec(),
                amount: 1,
                floor: 0,
                debit_id: 1,
                flags: 0,
            }],
            true,
        )
        .expect_err("DictDebit must be refused on encrypted dict");
    assert_eq!(debit_err.status_code(), StatusCode::InvalidArgument);

    // Advance clock past ttl_ms: DictGet filters expired entry without mutating, and DictCas
    // treats the expired entry as absent.
    clock.advance_ms(5_000);
    let got = writer
        .dict_get(oid, &[&b"openai"[..]], false)
        .expect("DictGet after TTL");
    assert_eq!(got.len(), 1);
    assert!(got[0].is_none(), "expired encrypted key must read absent");

    let secret_v3 = b"sk-live-fresh-after-ttl-33333";
    let cas_after_ttl = writer
        .dict_cas(oid, b"openai", None, Some(secret_v3), true)
        .expect("DictCas after TTL expiry");
    assert!(
        cas_after_ttl.swapped,
        "expired encrypted entry must behave as absent on DictCas"
    );

    let changes3 = watcher
        .dict_changes(oid, changes2.current_version, b"", 50, 0, false)
        .expect("DictChanges after TTL + CAS");
    assert_eq!(changes3.entries.len(), 1);
    assert_eq!(changes3.entries[0].value.as_deref(), Some(&secret_v3[..]));
    assert_no_plaintext_on_disk(tmp.path(), &[secret_v1, secret_v2, secret_v3]);

    handle.shutdown();
}
