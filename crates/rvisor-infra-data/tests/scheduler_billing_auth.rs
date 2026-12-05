#![forbid(unsafe_code)]

//! End-to-end mTLS authorization tests for narrowly scoped `SvidRoleKind::Scheduler`
//! `DictDebit` access on `rvisor.control` / `rvisor.billing.quotas` (#3151, #2903).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ServerConfig};
use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BILLING_QUOTAS_DICT_NAME, BoundAddress, CONTROL_NAMESPACE, CreateOrOpenReq,
    DEFAULT_DATA_CLIENT_ROLES, DEFAULT_DATA_SVID_SHARD, DEFAULT_MAX_BLOB_ROOTS_TOTAL,
    DICT_DEBIT_FLAG_CREATE_IF_MISSING, DataClient, DataError, DataRaftPeerMtlsConfig,
    DataRaftStateMachine, DataServer, DataServerHandle, DataService, DataServiceConfig,
    DictDebitItem, DictDebitStatus, DictDeltaEntry, DictTxWrite, ObjectKind, Opcode,
    QuotaAccountValue, RaftDataLog, StatusCode, SystemClock,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, PeerPolicy,
    RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TwoLoopAuthority, build_mtls_client_config,
    build_mtls_server_config, now_unix_secs,
};

const PROPOSAL_TIMEOUT: Duration = Duration::from_secs(10);
const TRUST_DOMAIN: &str = "rvisor.test";
const REGION_US: &str = "us-west";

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

fn assert_unauthorized_reserved(err: &DataError, role: &str, forbidden_substring: &str) {
    assert_eq!(
        err.status_code(),
        StatusCode::Unauthorized,
        "expected Unauthorized (status 12), got {err:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains(role),
        "Unauthorized message must name role '{role}': {msg}"
    );
    assert!(
        msg.contains("reserved"),
        "Unauthorized message must state namespace is reserved: {msg}"
    );
    if !forbidden_substring.is_empty() {
        assert!(
            !msg.contains(forbidden_substring),
            "Unauthorized message must not echo object name '{forbidden_substring}': {msg}"
        );
    }
}

fn assert_unauthorized_op(err: &DataError, role: &str, opcode: Opcode) {
    assert_eq!(
        err.status_code(),
        StatusCode::Unauthorized,
        "expected Unauthorized (status 12), got {err:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains(role),
        "Unauthorized message must name role '{role}': {msg}"
    );
    assert!(
        msg.contains(&format!("{opcode:?}")),
        "Unauthorized message must name opcode '{opcode:?}': {msg}"
    );
}

fn assert_not_found(err: &DataError) {
    assert_eq!(
        err.status_code(),
        StatusCode::NotFound,
        "expected NotFound (status 3), got {err:?}"
    );
}

struct RaftReplica {
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    raft_log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    server: Option<DataServerHandle>,
    client_addr: SocketAddr,
}

impl Drop for RaftReplica {
    fn drop(&mut self) {
        if let Some(s) = self.server.take() {
            s.shutdown();
        }
        self.raft.shutdown();
    }
}

fn wait_for_raft_leader(
    replicas: &HashMap<NodeId, RaftReplica>,
    timeout: Duration,
    exclude: Option<NodeId>,
) -> NodeId {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let best = replicas
            .iter()
            .filter(|&(&id, r)| Some(id) != exclude && !r.raft.is_stopped() && r.raft.is_leader())
            .max_by_key(|(_, r)| r.raft.leader_term())
            .map(|(&id, _)| id);
        if let Some(lid) = best
            && replicas[&lid].raft.read_index().is_ok()
        {
            return lid;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("timed out waiting for Raft leader (exclude={exclude:?})");
}

#[test]
fn mtls_scheduler_scoped_billing_quota_debit_and_fail_closed_refusals() {
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-1"),
    );
    let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-1"));
    let sched_cfg = make_client_cfg(&authority, &SvidRole::scheduler(REGION_US, "sched-1"));
    let worker_cfg = make_client_cfg(&authority, &SvidRole::worker(REGION_US, "w-1"));
    let auto_cfg = make_client_cfg(&authority, &SvidRole::autoscaler(REGION_US, "as-1"));

    let svc = Arc::new(DataService::in_memory());
    let handle = DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&svc), srv_cfg)
        .expect("bind_tcp_tls")
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .spawn();
    let addr = tcp_addr(handle.bound_addr());

    let mut api = DataClient::connect_tcp_tls_default_name(addr, api_cfg).expect("connect api");
    let mut scheduler =
        DataClient::connect_tcp_tls_default_name(addr, sched_cfg).expect("connect scheduler");
    let mut worker =
        DataClient::connect_tcp_tls_default_name(addr, worker_cfg).expect("connect worker");
    let mut autoscaler =
        DataClient::connect_tcp_tls_default_name(addr, auto_cfg).expect("connect autoscaler");

    // 1. Scheduler creates/opens `rvisor.control` / `rvisor.billing.quotas` (Dict) and runs
    //    credit, debit, zero-amount balance query, and idempotent replay.
    let mut create_req = CreateOrOpenReq::named(
        ObjectKind::Dict,
        CONTROL_NAMESPACE,
        BILLING_QUOTAS_DICT_NAME,
    );
    create_req.durable_default = true;
    let created = scheduler
        .create_or_open(&create_req)
        .expect("scheduler create_or_open billing quotas dict");
    assert!(created.created);
    assert_eq!(created.kind, ObjectKind::Dict);

    let opened_typed = scheduler
        .open_object(
            CONTROL_NAMESPACE,
            BILLING_QUOTAS_DICT_NAME,
            Some(ObjectKind::Dict),
        )
        .expect("scheduler open_object typed Dict");
    assert_eq!(opened_typed.object_id, created.object_id);

    let opened_untyped = scheduler
        .open_object(CONTROL_NAMESPACE, BILLING_QUOTAS_DICT_NAME, None)
        .expect("scheduler open_object untyped");
    assert_eq!(opened_untyped.object_id, created.object_id);

    let billing_id = created.object_id;
    let credit_resp = scheduler
        .dict_debit(
            billing_id,
            &[DictDebitItem {
                account_key: b"acct-1".to_vec(),
                amount: -1_000,
                floor: 0,
                debit_id: 1,
                flags: DICT_DEBIT_FLAG_CREATE_IF_MISSING,
            }],
            true,
        )
        .expect("scheduler credit");
    assert_eq!(credit_resp.outcomes.len(), 1);
    assert_eq!(credit_resp.outcomes[0].status, DictDebitStatus::Applied);
    assert_eq!(credit_resp.outcomes[0].new_balance, 1_000);
    assert_eq!(credit_resp.outcomes[0].total_debited, 0);

    let debit_item = DictDebitItem {
        account_key: b"acct-1".to_vec(),
        amount: 250,
        floor: 0,
        debit_id: 2,
        flags: 0,
    };
    let debit_resp = scheduler
        .dict_debit(billing_id, std::slice::from_ref(&debit_item), true)
        .expect("scheduler debit");
    assert_eq!(debit_resp.outcomes[0].status, DictDebitStatus::Applied);
    assert!(!debit_resp.outcomes[0].deduplicated);
    assert_eq!(debit_resp.outcomes[0].new_balance, 750);
    assert_eq!(debit_resp.outcomes[0].actual_debited, 250);
    assert_eq!(debit_resp.outcomes[0].total_debited, 250);

    // Idempotent replay with the same debit_id does not double-debit.
    let replay_resp = scheduler
        .dict_debit(billing_id, &[debit_item], true)
        .expect("scheduler idempotent replay");
    assert_eq!(replay_resp.outcomes[0].status, DictDebitStatus::Applied);
    assert!(replay_resp.outcomes[0].deduplicated);
    assert_eq!(replay_resp.outcomes[0].new_balance, 750);
    assert_eq!(replay_resp.outcomes[0].total_debited, 250);

    // Zero-amount balance query.
    let query_resp = scheduler
        .dict_debit(
            billing_id,
            &[DictDebitItem {
                account_key: b"acct-1".to_vec(),
                amount: 0,
                floor: 0,
                debit_id: 0,
                flags: 0,
            }],
            false,
        )
        .expect("scheduler zero-amount balance query");
    assert_eq!(query_resp.outcomes[0].status, DictDebitStatus::Applied);
    assert_eq!(query_resp.outcomes[0].new_balance, 750);
    assert_eq!(query_resp.outcomes[0].total_debited, 250);

    // `Api` observes the exact 16-byte `QuotaAccountValue` via `dict_get`.
    let api_got = api
        .dict_get(billing_id, &["acct-1"], false)
        .expect("api dict_get billing account");
    let raw = &api_got[0].as_ref().expect("account present").value;
    let decoded = QuotaAccountValue::decode(raw).expect("decode QuotaAccountValue");
    assert_eq!(decoded, QuotaAccountValue::new(750, 250));

    // 2. Scheduler is refused with Unauthorized on EVERY other dict/object opcode against
    //    `rvisor.control` / `rvisor.billing.quotas`, leaving balances intact.
    assert_unauthorized_reserved(
        &scheduler
            .dict_put(billing_id, &[("acct-1", "tampered")], true)
            .expect_err("scheduler dict_put"),
        "scheduler",
        BILLING_QUOTAS_DICT_NAME,
    );
    assert_unauthorized_reserved(
        &scheduler
            .dict_delete(billing_id, &["acct-1"], true)
            .expect_err("scheduler dict_delete"),
        "scheduler",
        BILLING_QUOTAS_DICT_NAME,
    );
    assert_unauthorized_reserved(
        &scheduler
            .dict_cas(billing_id, b"acct-1", Some(raw), Some(b"tampered"), true)
            .expect_err("scheduler dict_cas"),
        "scheduler",
        BILLING_QUOTAS_DICT_NAME,
    );
    assert_unauthorized_reserved(
        &scheduler
            .dict_tx(
                billing_id,
                &[] as &[(&str, u64)],
                &[DictTxWrite::Put {
                    key: b"acct-1".to_vec(),
                    value: b"tampered".to_vec(),
                }],
                true,
            )
            .expect_err("scheduler dict_tx"),
        "scheduler",
        BILLING_QUOTAS_DICT_NAME,
    );
    assert_unauthorized_reserved(
        &scheduler
            .dict_clear(billing_id, true)
            .expect_err("scheduler dict_clear"),
        "scheduler",
        BILLING_QUOTAS_DICT_NAME,
    );
    assert_unauthorized_reserved(
        &scheduler
            .dict_get(billing_id, &["acct-1"], false)
            .expect_err("scheduler dict_get"),
        "scheduler",
        BILLING_QUOTAS_DICT_NAME,
    );
    assert_unauthorized_reserved(
        &scheduler
            .dict_keys(billing_id, b"", 0, 10, false)
            .expect_err("scheduler dict_keys"),
        "scheduler",
        BILLING_QUOTAS_DICT_NAME,
    );
    assert_unauthorized_reserved(
        &scheduler
            .dict_scan(billing_id, b"", None, 10, 64, false)
            .expect_err("scheduler dict_scan"),
        "scheduler",
        BILLING_QUOTAS_DICT_NAME,
    );
    assert_unauthorized_reserved(
        &scheduler
            .dict_changes(billing_id, 0, b"", 10, 0, false)
            .expect_err("scheduler dict_changes"),
        "scheduler",
        BILLING_QUOTAS_DICT_NAME,
    );
    assert_unauthorized_reserved(
        &scheduler
            .dict_len(billing_id, false)
            .expect_err("scheduler dict_len"),
        "scheduler",
        BILLING_QUOTAS_DICT_NAME,
    );
    assert_unauthorized_reserved(
        &scheduler
            .delete_object(billing_id)
            .expect_err("scheduler delete_object"),
        "scheduler",
        BILLING_QUOTAS_DICT_NAME,
    );

    // Verify balances remain intact after all refused ops.
    let api_after = api
        .dict_get(billing_id, &["acct-1"], false)
        .expect("api dict_get after refusals");
    let decoded_after =
        QuotaAccountValue::decode(&api_after[0].as_ref().unwrap().value).expect("decode");
    assert_eq!(decoded_after, QuotaAccountValue::new(750, 250));

    // 3. Scheduler is refused with Unauthorized on CreateOrOpenObject / OpenObject for other
    //    reserved targets, non-Dict kinds, ephemeral dicts, and catalog/sync/blob ops.
    assert_unauthorized_reserved(
        &scheduler
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Dict,
                CONTROL_NAMESPACE,
                "secrets",
            ))
            .expect_err("scheduler create other dict in rvisor.control"),
        "scheduler",
        "secrets",
    );
    assert_unauthorized_reserved(
        &scheduler
            .open_object(CONTROL_NAMESPACE, "secrets", Some(ObjectKind::Dict))
            .expect_err("scheduler open other dict in rvisor.control"),
        "scheduler",
        "secrets",
    );
    assert_unauthorized_reserved(
        &scheduler
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Dict,
                "rvisor.other",
                BILLING_QUOTAS_DICT_NAME,
            ))
            .expect_err("scheduler create billing name in rvisor.other"),
        "scheduler",
        BILLING_QUOTAS_DICT_NAME,
    );
    assert_unauthorized_reserved(
        &scheduler
            .open_object(
                "rvisor.other",
                BILLING_QUOTAS_DICT_NAME,
                Some(ObjectKind::Dict),
            )
            .expect_err("scheduler open billing name in rvisor.other"),
        "scheduler",
        BILLING_QUOTAS_DICT_NAME,
    );
    for bad_kind in [ObjectKind::Counter, ObjectKind::Lock] {
        assert_unauthorized_reserved(
            &scheduler
                .create_or_open(&CreateOrOpenReq::named(
                    bad_kind,
                    CONTROL_NAMESPACE,
                    BILLING_QUOTAS_DICT_NAME,
                ))
                .expect_err("scheduler create non-Dict with billing name"),
            "scheduler",
            BILLING_QUOTAS_DICT_NAME,
        );
        assert_unauthorized_reserved(
            &scheduler
                .open_object(CONTROL_NAMESPACE, BILLING_QUOTAS_DICT_NAME, Some(bad_kind))
                .expect_err("scheduler open non-Dict with billing name"),
            "scheduler",
            BILLING_QUOTAS_DICT_NAME,
        );
    }
    assert_unauthorized_reserved(
        &scheduler
            .create_or_open(&CreateOrOpenReq::ephemeral(
                ObjectKind::Dict,
                CONTROL_NAMESPACE,
                0,
            ))
            .expect_err("scheduler create ephemeral dict in rvisor.control"),
        "scheduler",
        "",
    );
    assert_unauthorized_reserved(
        &scheduler
            .list_objects(CONTROL_NAMESPACE, None)
            .expect_err("scheduler list_objects rvisor.control"),
        "scheduler",
        "",
    );
    assert_unauthorized_reserved(
        &scheduler
            .object_scan(CONTROL_NAMESPACE, None, "", None, 10)
            .expect_err("scheduler object_scan rvisor.control"),
        "scheduler",
        "",
    );
    assert_unauthorized_op(
        &scheduler
            .blob_roots(DEFAULT_MAX_BLOB_ROOTS_TOTAL)
            .expect_err("scheduler blob_roots"),
        "scheduler",
        Opcode::BlobRoots,
    );
    assert_unauthorized_op(
        &scheduler
            .sync_dict_delta(
                CONTROL_NAMESPACE,
                BILLING_QUOTAS_DICT_NAME,
                2,
                &[DictDeltaEntry {
                    key: b"acct-1".to_vec(),
                    deleted: false,
                    hlc_ms: 1,
                    logical: 0,
                    region_id: 2,
                    value: vec![0u8; 16],
                }],
            )
            .expect_err("scheduler sync_dict_delta"),
        "scheduler",
        Opcode::SyncDictDelta,
    );

    // 4. Non-existence hiding for sibling reserved dicts and ListObjects("").
    let sibling = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            CONTROL_NAMESPACE,
            "other-dict",
        ))
        .expect("api create sibling reserved dict");
    api.dict_put(sibling.object_id, &[("k", "v")], true)
        .expect("api put sibling");
    let ordinary = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant.app",
            "ordinary-dict",
        ))
        .expect("api create ordinary dict");

    assert_not_found(
        &scheduler
            .dict_debit(
                sibling.object_id,
                &[DictDebitItem {
                    account_key: b"acct-1".to_vec(),
                    amount: 0,
                    floor: 0,
                    debit_id: 0,
                    flags: 0,
                }],
                false,
            )
            .expect_err("scheduler dict_debit on sibling reserved dict"),
    );
    assert_not_found(
        &scheduler
            .dict_get(sibling.object_id, &["k"], false)
            .expect_err("scheduler dict_get on sibling reserved dict"),
    );
    assert_not_found(
        &scheduler
            .dict_put(sibling.object_id, &[("k", "bad")], true)
            .expect_err("scheduler dict_put on sibling reserved dict"),
    );
    assert!(
        !scheduler
            .delete_object(sibling.object_id)
            .expect("scheduler delete_object on sibling reserved dict returns false"),
        "DeleteObject on another reserved object must return deleted=0"
    );

    // ListObjects("") omits all reserved objects (including billing quotas dict) for Scheduler.
    let listed = scheduler
        .list_objects("", None)
        .expect("scheduler list_objects empty ns");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].object_id, ordinary.object_id);
    assert_eq!(listed[0].namespace, "tenant.app");

    // 5. Worker and Autoscaler are still refused DictDebit on `rvisor.control/rvisor.billing.quotas`.
    let probe_debit = [DictDebitItem {
        account_key: b"acct-1".to_vec(),
        amount: 10,
        floor: 0,
        debit_id: 99,
        flags: 0,
    }];
    assert_not_found(
        &worker
            .dict_debit(billing_id, &probe_debit, true)
            .expect_err("worker dict_debit on billing dict must be NotFound"),
    );
    assert_unauthorized_reserved(
        &autoscaler
            .dict_debit(billing_id, &probe_debit, true)
            .expect_err("autoscaler dict_debit on billing dict must be Unauthorized"),
        "autoscaler",
        BILLING_QUOTAS_DICT_NAME,
    );

    drop(autoscaler);
    drop(worker);
    drop(scheduler);
    drop(api);
    handle.shutdown();
}

#[test]
fn mtls_scheduler_open_object_hides_non_dict_under_billing_name() {
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-1"),
    );
    let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-1"));
    let sched_cfg = make_client_cfg(&authority, &SvidRole::scheduler(REGION_US, "sched-1"));

    let svc = Arc::new(DataService::in_memory());
    let handle = DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&svc), srv_cfg)
        .expect("bind_tcp_tls")
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .spawn();
    let addr = tcp_addr(handle.bound_addr());

    let mut api = DataClient::connect_tcp_tls_default_name(addr, api_cfg).expect("connect api");
    let mut scheduler =
        DataClient::connect_tcp_tls_default_name(addr, sched_cfg).expect("connect scheduler");

    // If `rvisor.control/rvisor.billing.quotas` exists as a non-Dict (e.g. Counter), untyped
    // `OpenObject` by Scheduler must return NotFound rather than revealing or opening it.
    let counter = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            CONTROL_NAMESPACE,
            BILLING_QUOTAS_DICT_NAME,
        ))
        .expect("api create counter under billing name");

    assert_not_found(
        &scheduler
            .open_object(CONTROL_NAMESPACE, BILLING_QUOTAS_DICT_NAME, None)
            .expect_err("scheduler untyped open must hide non-Dict"),
    );
    assert_not_found(
        &scheduler
            .open_object(
                CONTROL_NAMESPACE,
                BILLING_QUOTAS_DICT_NAME,
                Some(ObjectKind::Dict),
            )
            .expect_err("scheduler typed Dict open must hide non-Dict"),
    );
    assert_not_found(
        &scheduler
            .counter_get(counter.object_id, false)
            .expect_err("scheduler by-id counter_get on non-Dict must be NotFound"),
    );

    drop(scheduler);
    drop(api);
    handle.shutdown();
}

#[test]
fn mtls_three_node_raft_scheduler_billing_debit_failover_and_refusals() {
    let authority = new_authority();
    let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-raft"));
    let sched_cfg = make_client_cfg(&authority, &SvidRole::scheduler(REGION_US, "sched-raft"));

    let ids: [NodeId; 3] = [1, 2, 3];
    let mut bounds = Vec::with_capacity(3);
    let mut raft_addrs = Vec::with_capacity(3);
    let mut rvdt_cfgs = HashMap::new();

    for &id in &ids {
        let role = SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, format!("node-{id}"));
        let svid = SvidId::from_role(TRUST_DOMAIN, &role).unwrap();
        let leaf = authority
            .issue_leaf(&svid, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let resolver = Arc::new(RotatingSvidStore::new(&leaf).unwrap());
        let peer_mtls = DataRaftPeerMtlsConfig::new(
            TRUST_DOMAIN,
            REGION_US,
            Arc::clone(&resolver),
            authority.trust_bundle_store(),
        )
        .build()
        .expect("build DataRaftPeerMtlsConfig");
        let rvdt_cfg = build_mtls_server_config(
            resolver,
            authority.trust_bundle_store(),
            PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, DEFAULT_DATA_CLIENT_ROLES),
        )
        .expect("build rvdt server cfg");
        let bound = BoundRaftNode::bind_ephemeral_with_mtls(peer_mtls.clone())
            .expect("bind_ephemeral_with_mtls");
        raft_addrs.push((id, bound.addr));
        bounds.push((id, bound, peer_mtls));
        rvdt_cfgs.insert(id, rvdt_cfg);
    }

    let cluster_cfg = ClusterConfig::voters_only(raft_addrs);
    let mut replicas: HashMap<NodeId, RaftReplica> = HashMap::new();
    let mut client_addrs = HashMap::new();

    for (id, bound, peer_mtls) in bounds {
        let mut rcfg = RaftConfig::new(id, cluster_cfg.clone(), WalDurability::InMemory, None);
        rcfg.heartbeat_interval_ms = 25;
        rcfg.election_timeout_min_ms = 120;
        rcfg.election_timeout_max_ms = 240;
        rcfg.check_quorum_timeout_ms = 500;
        rcfg.default_timeout = PROPOSAL_TIMEOUT;
        rcfg.lease_reads = true;
        rcfg = rcfg.with_peer_mtls(peer_mtls);

        let raft = Arc::new(
            RaftNode::spawn(rcfg, DataRaftStateMachine::new(REGION_US, 1), Some(bound))
                .expect("spawn RaftNode"),
        );
        let raft_log = Arc::new(
            RaftDataLog::from_node(Arc::clone(&raft)).with_proposal_timeout(PROPOSAL_TIMEOUT),
        );
        let svc = Arc::new(
            DataService::with_raft_log(
                DataServiceConfig {
                    region_name: REGION_US.into(),
                    region_id: 1,
                    ..DataServiceConfig::default()
                },
                Arc::clone(&raft_log),
                Arc::new(MemoryStore::new()),
                Arc::new(SystemClock::new()),
            )
            .expect("DataService::with_raft_log"),
        );
        let server = DataServer::bind_tcp_tls("127.0.0.1:0", svc, Arc::clone(&rvdt_cfgs[&id]))
            .expect("bind_tcp_tls")
            .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
            .spawn();
        let client_addr = tcp_addr(server.bound_addr());
        client_addrs.insert(id, client_addr.to_string());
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
    for rep in replicas.values() {
        for (&pid, addr) in &client_addrs {
            rep.raft_log.set_peer_addr(pid, addr.clone());
        }
    }

    let leader_id = wait_for_raft_leader(&replicas, Duration::from_secs(15), None);
    let follower_id = ids.into_iter().find(|&id| id != leader_id).unwrap();
    let leader_addr = replicas[&leader_id].client_addr;

    let mut sched_leader =
        DataClient::connect_tcp_tls_default_name(leader_addr, Arc::clone(&sched_cfg))
            .expect("scheduler leader");

    // Scheduler creates the billing quotas dict and runs durable credit + debit through Raft.
    let mut create_req = CreateOrOpenReq::named(
        ObjectKind::Dict,
        CONTROL_NAMESPACE,
        BILLING_QUOTAS_DICT_NAME,
    );
    create_req.durable_default = true;
    let billing = sched_leader
        .create_or_open(&create_req)
        .expect("scheduler create billing dict on Raft leader");

    let credit_resp = sched_leader
        .dict_debit(
            billing.object_id,
            &[DictDebitItem {
                account_key: b"tenant-raft".to_vec(),
                amount: -5_000,
                floor: 0,
                debit_id: 101,
                flags: DICT_DEBIT_FLAG_CREATE_IF_MISSING,
            }],
            true,
        )
        .expect("scheduler durable credit on Raft leader");
    assert_eq!(credit_resp.outcomes[0].new_balance, 5_000);

    let debit_resp = sched_leader
        .dict_debit(
            billing.object_id,
            &[DictDebitItem {
                account_key: b"tenant-raft".to_vec(),
                amount: 1_200,
                floor: 0,
                debit_id: 102,
                flags: 0,
            }],
            true,
        )
        .expect("scheduler durable debit on Raft leader");
    assert_eq!(debit_resp.outcomes[0].new_balance, 3_800);
    assert_eq!(debit_resp.outcomes[0].total_debited, 1_200);

    // Refused Scheduler mutating ops must be rejected BEFORE Raft proposal (last_index and
    // commit_index unchanged).
    let commit_before = replicas[&leader_id].raft.commit_index();
    let last_before = replicas[&leader_id].raft.last_index();

    assert_unauthorized_reserved(
        &sched_leader
            .dict_put(billing.object_id, &[("tenant-raft", "tampered")], true)
            .expect_err("scheduler dict_put on billing dict must be refused before proposal"),
        "scheduler",
        BILLING_QUOTAS_DICT_NAME,
    );
    assert_unauthorized_reserved(
        &sched_leader
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Dict,
                CONTROL_NAMESPACE,
                "other",
            ))
            .expect_err("scheduler create rvisor.control/other must be refused before proposal"),
        "scheduler",
        "other",
    );
    assert_eq!(
        replicas[&leader_id].raft.last_index(),
        last_before,
        "refused scheduler mutating ops must not append to Raft log"
    );
    assert_eq!(
        replicas[&leader_id].raft.commit_index(),
        commit_before,
        "refused scheduler mutating ops must not advance commit_index"
    );

    drop(sched_leader);

    // Transfer leadership to a follower and verify the durable balance persists on the new leader.
    replicas[&leader_id]
        .raft
        .transfer_leadership(Some(follower_id), Duration::from_secs(15))
        .expect("transfer_leadership");
    let new_leader_id = wait_for_raft_leader(&replicas, Duration::from_secs(15), Some(leader_id));
    let new_leader_addr = replicas[&new_leader_id].client_addr;

    let mut sched_new =
        DataClient::connect_tcp_tls_default_name(new_leader_addr, Arc::clone(&sched_cfg))
            .expect("scheduler new leader");
    let mut api_new =
        DataClient::connect_tcp_tls_default_name(new_leader_addr, api_cfg).expect("api new leader");

    let opened_new = sched_new
        .open_object(
            CONTROL_NAMESPACE,
            BILLING_QUOTAS_DICT_NAME,
            Some(ObjectKind::Dict),
        )
        .expect("scheduler open billing dict on new leader");
    assert_eq!(opened_new.object_id, billing.object_id);

    // Zero-amount query via Scheduler and DictGet via Api both see (3800, 1200).
    let query_new = sched_new
        .dict_debit(
            billing.object_id,
            &[DictDebitItem {
                account_key: b"tenant-raft".to_vec(),
                amount: 0,
                floor: 0,
                debit_id: 0,
                flags: 0,
            }],
            false,
        )
        .expect("scheduler query on new leader");
    assert_eq!(query_new.outcomes[0].status, DictDebitStatus::Applied);
    assert_eq!(query_new.outcomes[0].new_balance, 3_800);
    assert_eq!(query_new.outcomes[0].total_debited, 1_200);

    // Replay of debit_id=102 on the new leader is still deduplicated.
    let replay_new = sched_new
        .dict_debit(
            billing.object_id,
            &[DictDebitItem {
                account_key: b"tenant-raft".to_vec(),
                amount: 1_200,
                floor: 0,
                debit_id: 102,
                flags: 0,
            }],
            true,
        )
        .expect("scheduler replay on new leader");
    assert!(replay_new.outcomes[0].deduplicated);
    assert_eq!(replay_new.outcomes[0].new_balance, 3_800);
    assert_eq!(replay_new.outcomes[0].total_debited, 1_200);

    let api_val = api_new
        .dict_get(billing.object_id, &["tenant-raft"], false)
        .expect("api dict_get on new leader");
    let decoded = QuotaAccountValue::decode(&api_val[0].as_ref().unwrap().value).expect("decode");
    assert_eq!(decoded, QuotaAccountValue::new(3_800, 1_200));
}
