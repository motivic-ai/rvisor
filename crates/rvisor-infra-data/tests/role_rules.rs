#![forbid(unsafe_code)]

//! End-to-end mTLS namespace-authorization tests for `rvisor-infra-data` (#1555, #1606 PR 1).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ServerConfig};
use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BinWriter, BoundAddress, Consistency, CounterDeltaSlot, CreateOrOpenReq,
    DEFAULT_DATA_CLIENT_ROLES, DEFAULT_DATA_SVID_SHARD, DataClient, DataError,
    DataRaftPeerMtlsConfig, DataRaftStateMachine, DataServer, DataServerHandle, DataService,
    DataServiceConfig, DictDeltaEntry, DictTxWrite, DurabilityMode, FLAG_DURABLE, ListenEndpoint,
    LocalWalDataLog, LockMode, ObjectKind, Opcode, RaftDataLog, StatusCode, SystemClock,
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

const TRUST_DOMAIN: &str = "rvisor.test";
const REGION_US: &str = "us-west";
const REGION_EU: &str = "eu-west";
const RESERVED_NS: &str = "rvisor.control";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-data-role-rules-{tag}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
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

fn assert_unauthorized_for_role(err: &DataError, role: &str, forbidden_substring: &str) {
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

fn assert_not_found(err: &DataError) {
    assert_eq!(
        err.status_code(),
        StatusCode::NotFound,
        "expected NotFound (status 3), got {err:?}"
    );
}

#[test]
fn mtls_reserved_namespace_role_rules_all_primitives_and_sessions() {
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-1"),
    );
    let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-1"));
    let auto_cfg = make_client_cfg(&authority, &SvidRole::autoscaler(REGION_US, "as-1"));
    let worker_cfg = make_client_cfg(&authority, &SvidRole::worker(REGION_US, "w-1"));
    let other_log_cfg = make_client_cfg(&authority, &SvidRole::log(REGION_US, "0", "log-1"));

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
    let mut other_log =
        DataClient::connect_tcp_tls_default_name(addr, other_log_cfg).expect("connect other_log");

    // 1. `api` creates one object of each kind in `rvisor.control`, plus one ephemeral object
    //    attached to an `api` session, and one ordinary object in `tenant.app`.
    let ring = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Ring,
            RESERVED_NS,
            "ctrl-ring",
        ))
        .expect("api create ring");
    api.ring_append_batch(ring.object_id, &[b"r0"], false)
        .expect("api ring append");

    let queue = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            RESERVED_NS,
            "ctrl-queue",
        ))
        .expect("api create queue");
    api.queue_put_batch(queue.object_id, &[b"q0"], false)
        .expect("api queue put");

    let dict = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            RESERVED_NS,
            "functions",
        ))
        .expect("api create dict");
    api.dict_put(dict.object_id, &[("fn-a", "spec-v1")], false)
        .expect("api dict put");

    let counter = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            RESERVED_NS,
            "ctrl-counter",
        ))
        .expect("api create counter");
    api.counter_add(counter.object_id, 42, false)
        .expect("api counter add");

    let lock = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            RESERVED_NS,
            "ctrl-lock",
        ))
        .expect("api create lock");
    let lock_grant = api
        .lock_acquire(lock.object_id, "api-holder", LockMode::Exclusive, 30_000, 0)
        .expect("api lock acquire");

    let fut = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Future,
            RESERVED_NS,
            "ctrl-future",
        ))
        .expect("api create future");

    let (api_sid, _) = api.open_session(60_000, "api-sess").expect("api session");
    let mut eph_req = CreateOrOpenReq::ephemeral(ObjectKind::Dict, RESERVED_NS, api_sid);
    eph_req.durable_default = false;
    let eph_dict = api.create_or_open(&eph_req).expect("api create ephemeral");
    api.dict_put(eph_dict.object_id, &[("eph", "alive")], false)
        .expect("api eph put");

    let ordinary_dict = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant.app",
            "public-dict",
        ))
        .expect("api create ordinary dict");
    api.dict_put(ordinary_dict.object_id, &[("k", "v")], false)
        .expect("api ordinary put");

    // 2. `worker` is refused by name on `rvisor.control` (status 12, names role + reserved,
    //    never echoes object name).
    let err = worker
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            RESERVED_NS,
            "secret-fn-name",
        ))
        .expect_err("worker create in reserved");
    assert_unauthorized_for_role(&err, "worker", "secret-fn-name");

    let err = worker
        .list_objects(RESERVED_NS, None)
        .expect_err("worker list reserved");
    assert_unauthorized_for_role(&err, "worker", "functions");

    let err = worker
        .sync_dict_delta(
            RESERVED_NS,
            "functions",
            2,
            &[DictDeltaEntry {
                key: b"fn-a".to_vec(),
                deleted: false,
                hlc_ms: 999_999_999_999,
                logical: 1,
                region_id: 2,
                value: b"pwned".to_vec(),
            }],
        )
        .expect_err("worker sync_dict_delta reserved");
    assert_unauthorized_for_role(&err, "worker", "functions");

    let err = worker
        .sync_counter_delta(
            RESERVED_NS,
            "ctrl-counter",
            2,
            &[CounterDeltaSlot {
                region_id: 2,
                pos: 100,
                neg: 0,
            }],
        )
        .expect_err("worker sync_counter_delta reserved");
    assert_unauthorized_for_role(&err, "worker", "ctrl-counter");

    // `ListObjects("")` as `worker` omits every reserved object and counts only ordinary objects.
    let worker_all = worker.list_objects("", None).expect("worker list all");
    assert_eq!(worker_all.len(), 1, "worker must only see ordinary objects");
    assert_eq!(worker_all[0].object_id, ordinary_dict.object_id);
    assert_eq!(worker_all[0].namespace, "tenant.app");

    // 3. `worker` is refused by guessed `object_id` across EVERY opcode family with NotFound
    //    (identical to missing id, and before kind checks so KindMismatch never leaks).
    let missing_err = worker
        .dict_get(999_999, &["k"], false)
        .expect_err("missing dict");
    assert_not_found(&missing_err);

    // Wrong-kind probe on reserved Ring id must also return NotFound, not KindMismatch.
    assert_not_found(
        &worker
            .dict_get(ring.object_id, &["k"], false)
            .expect_err("worker wrong-kind probe"),
    );

    // Ring
    assert_not_found(
        &worker
            .ring_append_batch(ring.object_id, &[b"bad"], false)
            .expect_err("worker ring append"),
    );
    assert_not_found(
        &worker
            .ring_fetch(ring.object_id, "r", 0, 10, 4096, 0)
            .expect_err("worker ring fetch"),
    );
    assert_not_found(
        &worker
            .ring_seek(ring.object_id, "r", 0)
            .expect_err("worker ring seek"),
    );
    assert_not_found(
        &worker
            .ring_stats(ring.object_id)
            .expect_err("worker ring stats"),
    );

    // Queue
    assert_not_found(
        &worker
            .queue_put_batch(queue.object_id, &[b"bad"], false)
            .expect_err("worker queue put"),
    );
    assert_not_found(
        &worker
            .queue_get(queue.object_id, "c", 1, 0, 5_000, false)
            .expect_err("worker queue get"),
    );
    assert_not_found(
        &worker
            .queue_ack(queue.object_id, &[1], false)
            .expect_err("worker queue ack"),
    );
    assert_not_found(
        &worker
            .queue_nack(queue.object_id, &[1])
            .expect_err("worker queue nack"),
    );
    assert_not_found(
        &worker
            .queue_stats(queue.object_id)
            .expect_err("worker queue stats"),
    );

    // Dict
    assert_not_found(
        &worker
            .dict_get(dict.object_id, &["fn-a"], false)
            .expect_err("worker dict get"),
    );
    assert_not_found(
        &worker
            .dict_put(dict.object_id, &[("fn-a", "pwned")], false)
            .expect_err("worker dict put"),
    );
    assert_not_found(
        &worker
            .dict_delete(dict.object_id, &["fn-a"], false)
            .expect_err("worker dict delete"),
    );
    assert_not_found(
        &worker
            .dict_cas(
                dict.object_id,
                b"fn-a",
                Some(b"spec-v1"),
                Some(b"pwned"),
                false,
            )
            .expect_err("worker dict cas"),
    );
    assert_not_found(
        &worker
            .dict_keys(dict.object_id, b"", 0, 10, false)
            .expect_err("worker dict keys"),
    );
    assert_not_found(
        &worker
            .dict_tx::<&[u8]>(
                dict.object_id,
                &[],
                &[DictTxWrite::Put {
                    key: b"fn-a".to_vec(),
                    value: b"pwned".to_vec(),
                }],
                false,
            )
            .expect_err("worker dict tx"),
    );
    assert_not_found(
        &worker
            .dict_len(dict.object_id, false)
            .expect_err("worker dict len"),
    );
    assert_not_found(
        &worker
            .dict_clear(dict.object_id, false)
            .expect_err("worker dict clear"),
    );

    // Counter
    assert_not_found(
        &worker
            .counter_add(counter.object_id, 100, false)
            .expect_err("worker counter add"),
    );
    assert_not_found(
        &worker
            .counter_get(counter.object_id, false)
            .expect_err("worker counter get"),
    );
    assert_not_found(
        &worker
            .counter_set(counter.object_id, 0, false)
            .expect_err("worker counter set"),
    );
    assert_not_found(
        &worker
            .counter_cas(counter.object_id, 42, 0, false)
            .expect_err("worker counter cas"),
    );

    // Lock
    assert_not_found(
        &worker
            .lock_acquire(lock.object_id, "w", LockMode::Exclusive, 5_000, 0)
            .expect_err("worker lock acquire"),
    );
    assert_not_found(
        &worker
            .lock_release(lock.object_id, "api-holder", lock_grant.fencing_token)
            .expect_err("worker lock release"),
    );
    assert_not_found(
        &worker
            .lock_renew(
                lock.object_id,
                "api-holder",
                lock_grant.fencing_token,
                5_000,
            )
            .expect_err("worker lock renew"),
    );
    assert_not_found(
        &worker
            .lock_check(lock.object_id, "api-holder", lock_grant.fencing_token)
            .expect_err("worker lock check"),
    );

    // Future
    assert_not_found(
        &worker
            .future_resolve(fut.object_id, fut.write_token, false, 0, b"bad")
            .expect_err("worker future resolve"),
    );
    assert_not_found(
        &worker
            .future_await(fut.object_id, fut.read_token, 0)
            .expect_err("worker future await"),
    );
    assert_not_found(
        &worker
            .future_subscribe(fut.object_id, fut.read_token, "sub", 0)
            .expect_err("worker future subscribe"),
    );
    assert_not_found(
        &worker
            .future_ack_notification(fut.object_id, 1)
            .expect_err("worker future ack"),
    );

    // DeleteObject by worker returns false (identical to missing id) without deleting.
    assert!(!worker.delete_object(999_999).expect("delete missing"));
    assert!(
        !worker
            .delete_object(dict.object_id)
            .expect("worker delete reserved must look identical to missing")
    );

    // CloseSession by worker on `api_sid` (which holds a reserved ephemeral object) returns 0
    // and does NOT reap `eph_dict`.
    assert_eq!(
        worker
            .close_session(api_sid)
            .expect("worker close api session"),
        0
    );

    // Pipelined durable-burst path: worker and autoscaler send 2 back-to-back FLAG_DURABLE
    // CounterAdd frames on the reserved counter so `dispatch_durable_burst` triggers.
    let mut b1 = BinWriter::with_capacity(16);
    b1.write_u64(counter.object_id);
    b1.write_i64(5);
    let mut b2 = BinWriter::with_capacity(16);
    b2.write_u64(counter.object_id);
    b2.write_i64(7);
    worker
        .send_pipelined(Opcode::CounterAdd, FLAG_DURABLE, b1.as_slice())
        .expect("pipe 1");
    worker
        .send_pipelined(Opcode::CounterAdd, FLAG_DURABLE, b2.as_slice())
        .expect("pipe 2");
    worker.flush().expect("flush pipe");
    assert_not_found(&worker.recv_raw().expect_err("worker burst 1"));
    assert_not_found(&worker.recv_raw().expect_err("worker burst 2"));

    autoscaler
        .send_pipelined(Opcode::CounterAdd, FLAG_DURABLE, b1.as_slice())
        .expect("as pipe 1");
    autoscaler
        .send_pipelined(Opcode::CounterAdd, FLAG_DURABLE, b2.as_slice())
        .expect("as pipe 2");
    autoscaler.flush().expect("as flush pipe");
    assert_unauthorized_for_role(
        &autoscaler.recv_raw().expect_err("autoscaler burst 1"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler.recv_raw().expect_err("autoscaler burst 2"),
        "autoscaler",
        "",
    );

    // Non-data `Log` shard (`shard = "0"`) is NOT a data node and must be refused on reserved ns.
    let err = other_log
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            RESERVED_NS,
            "from-log-0",
        ))
        .expect_err("non-data log shard create in reserved");
    assert_unauthorized_for_role(&err, "log", "from-log-0");
    assert_not_found(
        &other_log
            .dict_get(dict.object_id, &["fn-a"], false)
            .expect_err("non-data log shard dict get"),
    );

    // 4. `autoscaler` CAN run every read opcode on `rvisor.control`, and is refused with
    //    `Unauthorized` on every write opcode.
    let as_list = autoscaler
        .list_objects(RESERVED_NS, None)
        .expect("autoscaler list reserved");
    assert_eq!(as_list.len(), 7, "autoscaler sees all 7 reserved objects");
    let as_all = autoscaler
        .list_objects("", None)
        .expect("autoscaler list all");
    assert_eq!(as_all.len(), 8);

    let rf = autoscaler
        .ring_fetch(ring.object_id, "as", 0, 10, 4096, 0)
        .expect("autoscaler ring fetch");
    assert_eq!(rf.items.len(), 1);
    assert_eq!(rf.items[0].payload, b"r0");
    autoscaler
        .ring_seek(ring.object_id, "as", 0)
        .expect("autoscaler ring seek");
    let rs = autoscaler
        .ring_stats(ring.object_id)
        .expect("autoscaler ring stats");
    assert_eq!(rs.len, 1);

    let qs = autoscaler
        .queue_stats(queue.object_id)
        .expect("autoscaler queue stats");
    assert_eq!(qs.queued, 1);

    let dg = autoscaler
        .dict_get(dict.object_id, &["fn-a"], false)
        .expect("autoscaler dict get");
    assert_eq!(dg[0].as_ref().unwrap().value, b"spec-v1");
    let dk = autoscaler
        .dict_keys(dict.object_id, b"", 0, 10, false)
        .expect("autoscaler dict keys");
    assert_eq!(dk.keys.len(), 1);
    assert_eq!(
        autoscaler
            .dict_len(dict.object_id, false)
            .expect("autoscaler dict len"),
        1
    );

    assert_eq!(
        autoscaler
            .counter_get(counter.object_id, false)
            .expect("autoscaler counter get"),
        42
    );

    let lc = autoscaler
        .lock_check(lock.object_id, "api-holder", lock_grant.fencing_token)
        .expect("autoscaler lock check");
    assert_eq!(lc.fencing_token, lock_grant.fencing_token);

    let fa = autoscaler
        .future_await(fut.object_id, fut.read_token, 0)
        .expect("autoscaler future await");
    assert!(!fa.resolved);

    // Every write opcode by `autoscaler` on `rvisor.control` must return Unauthorized.
    assert_unauthorized_for_role(
        &autoscaler
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Dict,
                RESERVED_NS,
                "as-new",
            ))
            .expect_err("autoscaler create"),
        "autoscaler",
        "as-new",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .delete_object(dict.object_id)
            .expect_err("autoscaler delete"),
        "autoscaler",
        "functions",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .ring_append_batch(ring.object_id, &[b"nope"], false)
            .expect_err("autoscaler ring append"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .queue_put_batch(queue.object_id, &[b"nope"], false)
            .expect_err("autoscaler queue put"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .queue_get(queue.object_id, "as", 1, 0, 5_000, false)
            .expect_err("autoscaler queue get"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .queue_ack(queue.object_id, &[1], false)
            .expect_err("autoscaler queue ack"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .queue_nack(queue.object_id, &[1])
            .expect_err("autoscaler queue nack"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .dict_put(dict.object_id, &[("fn-a", "nope")], false)
            .expect_err("autoscaler dict put"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .dict_delete(dict.object_id, &["fn-a"], false)
            .expect_err("autoscaler dict delete"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .dict_cas(
                dict.object_id,
                b"fn-a",
                Some(b"spec-v1"),
                Some(b"nope"),
                false,
            )
            .expect_err("autoscaler dict cas"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .dict_tx::<&[u8]>(
                dict.object_id,
                &[],
                &[DictTxWrite::Put {
                    key: b"fn-a".to_vec(),
                    value: b"nope".to_vec(),
                }],
                false,
            )
            .expect_err("autoscaler dict tx"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .dict_clear(dict.object_id, false)
            .expect_err("autoscaler dict clear"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .counter_add(counter.object_id, 1, false)
            .expect_err("autoscaler counter add"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .counter_set(counter.object_id, 0, false)
            .expect_err("autoscaler counter set"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .counter_cas(counter.object_id, 42, 0, false)
            .expect_err("autoscaler counter cas"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .lock_acquire(lock.object_id, "as", LockMode::Exclusive, 5_000, 0)
            .expect_err("autoscaler lock acquire"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .lock_release(lock.object_id, "api-holder", lock_grant.fencing_token)
            .expect_err("autoscaler lock release"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .lock_renew(
                lock.object_id,
                "api-holder",
                lock_grant.fencing_token,
                5_000,
            )
            .expect_err("autoscaler lock renew"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .future_resolve(fut.object_id, fut.write_token, false, 0, b"nope")
            .expect_err("autoscaler future resolve"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .future_subscribe(fut.object_id, fut.read_token, "as", 0)
            .expect_err("autoscaler future subscribe"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .future_ack_notification(fut.object_id, 1)
            .expect_err("autoscaler future ack"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .sync_dict_delta(RESERVED_NS, "functions", 2, &[])
            .expect_err("autoscaler sync dict"),
        "autoscaler",
        "functions",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .sync_counter_delta(RESERVED_NS, "ctrl-counter", 2, &[])
            .expect_err("autoscaler sync counter"),
        "autoscaler",
        "ctrl-counter",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .close_session(api_sid)
            .expect_err("autoscaler close api session"),
        "autoscaler",
        "",
    );

    // 5. Read every reserved object back as `api` to verify ZERO state change.
    assert_eq!(api.ring_stats(ring.object_id).unwrap().len, 1);
    assert_eq!(api.queue_stats(queue.object_id).unwrap().queued, 1);
    let got_dict = api.dict_get(dict.object_id, &["fn-a"], false).unwrap();
    assert_eq!(got_dict[0].as_ref().unwrap().value, b"spec-v1");
    assert_eq!(got_dict[0].as_ref().unwrap().version, 1);
    assert_eq!(api.counter_get(counter.object_id, false).unwrap(), 42);
    assert_eq!(
        api.lock_check(lock.object_id, "api-holder", lock_grant.fencing_token)
            .unwrap()
            .fencing_token,
        lock_grant.fencing_token
    );
    assert!(
        !api.future_await(fut.object_id, fut.read_token, 0)
            .unwrap()
            .resolved
    );
    let got_eph = api.dict_get(eph_dict.object_id, &["eph"], false).unwrap();
    assert_eq!(got_eph[0].as_ref().unwrap().value, b"alive");

    // 6. Ordinary namespaces (`tenant.app`, `rvisor`, `rvisor_other`) behave as before for all 3.
    for (label, client) in [
        ("worker", &mut worker),
        ("autoscaler", &mut autoscaler),
        ("api", &mut api),
    ] {
        for ns in ["tenant.app", "rvisor", "rvisor_other"] {
            let obj = client
                .create_or_open(&CreateOrOpenReq::named(
                    ObjectKind::Dict,
                    ns,
                    format!("obj-{label}"),
                ))
                .expect("create in ordinary ns");
            client
                .dict_put(obj.object_id, &[("who", label)], false)
                .expect("put in ordinary ns");
            let got = client
                .dict_get(obj.object_id, &["who"], false)
                .expect("get in ordinary ns");
            assert_eq!(got[0].as_ref().unwrap().value, label.as_bytes());
            assert!(
                client
                    .delete_object(obj.object_id)
                    .expect("delete ordinary")
            );
        }
    }

    drop(other_log);
    drop(worker);
    drop(autoscaler);
    drop(api);
    handle.shutdown();
}

#[test]
fn mtls_waiting_calls_by_refused_caller_answer_immediately() {
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-wait"),
    );
    let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-wait"));
    let auto_cfg = make_client_cfg(&authority, &SvidRole::autoscaler(REGION_US, "as-wait"));
    let worker_cfg = make_client_cfg(&authority, &SvidRole::worker(REGION_US, "w-wait"));

    let svc = Arc::new(DataService::in_memory());
    let handle = DataServer::bind_tcp_tls("127.0.0.1:0", svc, srv_cfg)
        .expect("bind_tcp_tls")
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .spawn();
    let addr = tcp_addr(handle.bound_addr());

    let mut api = DataClient::connect_tcp_tls_default_name(addr, api_cfg).expect("connect api");
    let mut autoscaler =
        DataClient::connect_tcp_tls_default_name(addr, auto_cfg).expect("connect autoscaler");
    let mut worker =
        DataClient::connect_tcp_tls_default_name(addr, worker_cfg).expect("connect worker");

    let ring = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Ring,
            RESERVED_NS,
            "wait-ring",
        ))
        .unwrap();
    let queue = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            RESERVED_NS,
            "wait-queue",
        ))
        .unwrap();
    let lock = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            RESERVED_NS,
            "wait-lock",
        ))
        .unwrap();
    api.lock_acquire(lock.object_id, "api-owner", LockMode::Exclusive, 30_000, 0)
        .unwrap();
    let fut = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Future,
            RESERVED_NS,
            "wait-fut",
        ))
        .unwrap();

    // Every waiting call has wait_ms = 5_000; refused callers must answer immediately (< 1s).
    let max_wait = Duration::from_secs(1);

    let t0 = Instant::now();
    assert_not_found(
        &worker
            .queue_get(queue.object_id, "w", 1, 5_000, 10_000, false)
            .expect_err("worker queue_get wait"),
    );
    assert!(t0.elapsed() < max_wait, "worker QueueGet parked");

    let t0 = Instant::now();
    assert_not_found(
        &worker
            .lock_acquire(lock.object_id, "w", LockMode::Exclusive, 10_000, 5_000)
            .expect_err("worker lock_acquire wait"),
    );
    assert!(t0.elapsed() < max_wait, "worker LockAcquire parked");

    let t0 = Instant::now();
    assert_not_found(
        &worker
            .ring_fetch(ring.object_id, "w", 0, 1, 4096, 5_000)
            .expect_err("worker ring_fetch wait"),
    );
    assert!(t0.elapsed() < max_wait, "worker RingFetch parked");

    let t0 = Instant::now();
    assert_not_found(
        &worker
            .future_await(fut.object_id, fut.read_token, 5_000)
            .expect_err("worker future_await wait"),
    );
    assert!(t0.elapsed() < max_wait, "worker FutureAwait parked");

    let t0 = Instant::now();
    assert_not_found(
        &worker
            .future_subscribe(fut.object_id, fut.read_token, "w", 5_000)
            .expect_err("worker future_subscribe wait"),
    );
    assert!(t0.elapsed() < max_wait, "worker FutureSubscribe parked");

    let t0 = Instant::now();
    assert_unauthorized_for_role(
        &autoscaler
            .queue_get(queue.object_id, "as", 1, 5_000, 10_000, false)
            .expect_err("autoscaler queue_get wait"),
        "autoscaler",
        "",
    );
    assert!(t0.elapsed() < max_wait, "autoscaler QueueGet parked");

    let t0 = Instant::now();
    assert_unauthorized_for_role(
        &autoscaler
            .lock_acquire(lock.object_id, "as", LockMode::Exclusive, 10_000, 5_000)
            .expect_err("autoscaler lock_acquire wait"),
        "autoscaler",
        "",
    );
    assert!(t0.elapsed() < max_wait, "autoscaler LockAcquire parked");

    drop(worker);
    drop(autoscaler);
    drop(api);
    handle.shutdown();
}

struct RaftReplica {
    raft: Arc<RaftNode<DataRaftStateMachine>>,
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

#[test]
fn mtls_three_node_raft_refuses_before_proposal_and_follower_behaviour() {
    let authority = new_authority();
    let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-raft"));
    let auto_cfg = make_client_cfg(&authority, &SvidRole::autoscaler(REGION_US, "as-raft"));
    let worker_cfg = make_client_cfg(&authority, &SvidRole::worker(REGION_US, "w-raft"));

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
    let mut raft_logs = HashMap::new();
    let mut client_addrs = HashMap::new();

    for (id, bound, peer_mtls) in bounds {
        let mut rcfg = RaftConfig::new(id, cluster_cfg.clone(), WalDurability::InMemory, None);
        rcfg.heartbeat_interval_ms = 25;
        rcfg.election_timeout_min_ms = 120;
        rcfg.election_timeout_max_ms = 240;
        rcfg.check_quorum_timeout_ms = 500;
        rcfg.default_timeout = Duration::from_secs(10);
        rcfg.lease_reads = true;
        rcfg = rcfg.with_peer_mtls(peer_mtls);

        let raft = Arc::new(
            RaftNode::spawn(rcfg, DataRaftStateMachine::new(REGION_US, 1), Some(bound))
                .expect("spawn RaftNode"),
        );
        let raft_log = Arc::new(RaftDataLog::from_node(Arc::clone(&raft)));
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
        raft_logs.insert(id, raft_log);
        replicas.insert(
            id,
            RaftReplica {
                raft,
                server: Some(server),
                client_addr,
            },
        );
    }
    for rl in raft_logs.values() {
        for (&pid, addr) in &client_addrs {
            rl.set_peer_addr(pid, addr.clone());
        }
    }

    // Wait for a stable leader.
    let deadline = Instant::now() + Duration::from_secs(10);
    let leader_id = loop {
        if let Some(&id) = ids.iter().find(|&&id| replicas[&id].raft.is_leader()) {
            break id;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Raft leader"
        );
        thread::sleep(Duration::from_millis(20));
    };
    let follower_id = ids.into_iter().find(|&id| id != leader_id).unwrap();

    let leader_addr = replicas[&leader_id].client_addr;
    let follower_addr = replicas[&follower_id].client_addr;

    let mut api_leader =
        DataClient::connect_tcp_tls_default_name(leader_addr, Arc::clone(&api_cfg))
            .expect("api leader");
    let mut worker_leader =
        DataClient::connect_tcp_tls_default_name(leader_addr, Arc::clone(&worker_cfg))
            .expect("worker leader");
    let mut auto_leader =
        DataClient::connect_tcp_tls_default_name(leader_addr, Arc::clone(&auto_cfg))
            .expect("autoscaler leader");

    let dict = api_leader
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            RESERVED_NS,
            "functions",
        ))
        .expect("api create reserved dict");
    api_leader
        .dict_put(dict.object_id, &[("fn1", "v1")], true)
        .expect("api put reserved dict");

    let counter = api_leader
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            RESERVED_NS,
            "gen",
        ))
        .expect("api create reserved counter");
    api_leader
        .counter_add(counter.object_id, 7, true)
        .expect("api add reserved counter");

    let (api_sid, _) = api_leader
        .open_session(60_000, "raft-api-sess")
        .expect("api session");
    let eph = api_leader
        .create_or_open(&CreateOrOpenReq::ephemeral(
            ObjectKind::Dict,
            RESERVED_NS,
            api_sid,
        ))
        .expect("api ephemeral");
    api_leader
        .dict_put(eph.object_id, &[("ep", "1")], true)
        .expect("api eph put");

    let commit_before = replicas[&leader_id].raft.commit_index();
    let ver_before = api_leader
        .dict_get(dict.object_id, &["fn1"], false)
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .version;
    let cnt_before = api_leader.counter_get(counter.object_id, false).unwrap();

    // Refused mutations on the leader must NOT append any Raft log entry.
    assert_unauthorized_for_role(
        &worker_leader
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Dict,
                RESERVED_NS,
                "blocked",
            ))
            .expect_err("worker create"),
        "worker",
        "blocked",
    );
    assert_not_found(
        &worker_leader
            .dict_put(dict.object_id, &[("fn1", "bad")], true)
            .expect_err("worker dict_put"),
    );
    assert_not_found(
        &worker_leader
            .counter_add(counter.object_id, 99, true)
            .expect_err("worker counter_add"),
    );
    assert!(!worker_leader.delete_object(dict.object_id).unwrap());
    assert_eq!(worker_leader.close_session(api_sid).unwrap(), 0);

    assert_unauthorized_for_role(
        &auto_leader
            .dict_put(dict.object_id, &[("fn1", "bad-as")], true)
            .expect_err("autoscaler dict_put"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &auto_leader
            .counter_add(counter.object_id, 99, true)
            .expect_err("autoscaler counter_add"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &auto_leader
            .delete_object(dict.object_id)
            .expect_err("autoscaler delete"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &auto_leader
            .close_session(api_sid)
            .expect_err("autoscaler close_session"),
        "autoscaler",
        "",
    );

    let commit_after = replicas[&leader_id].raft.commit_index();
    assert_eq!(
        commit_after, commit_before,
        "refused calls must not propose any Raft log entry"
    );
    let got_after = api_leader
        .dict_get(dict.object_id, &["fn1"], false)
        .unwrap();
    assert_eq!(got_after[0].as_ref().unwrap().value, b"v1");
    assert_eq!(got_after[0].as_ref().unwrap().version, ver_before);
    assert_eq!(
        api_leader.counter_get(counter.object_id, false).unwrap(),
        cnt_before
    );
    assert_eq!(
        api_leader.dict_get(eph.object_id, &["ep"], false).unwrap()[0]
            .as_ref()
            .unwrap()
            .value,
        b"1"
    );

    // Follower behaviour: mutations and linearizable reads answer `NotLeader` identically for
    // allowed (`api`) and refused (`worker`, `autoscaler`) callers without depending on timing.
    let mut api_follower =
        DataClient::connect_tcp_tls_default_name(follower_addr, Arc::clone(&api_cfg))
            .expect("api follower");
    let mut worker_follower =
        DataClient::connect_tcp_tls_default_name(follower_addr, Arc::clone(&worker_cfg))
            .expect("worker follower");
    let mut auto_follower =
        DataClient::connect_tcp_tls_default_name(follower_addr, Arc::clone(&auto_cfg))
            .expect("autoscaler follower");

    for client in [&mut api_follower, &mut worker_follower, &mut auto_follower] {
        let err = client
            .dict_put(dict.object_id, &[("k", "v")], true)
            .expect_err("follower write must be NotLeader");
        assert_eq!(err.status_code(), StatusCode::NotLeader);

        let err = client
            .dict_get(dict.object_id, &["fn1"], false)
            .expect_err("follower linearizable read must be NotLeader");
        assert_eq!(err.status_code(), StatusCode::NotLeader);
    }

    // Wait for follower to catch up to `commit_before`, then verify `FLAG_STALE_OK`
    // reads on the follower still enforce the role rules.
    let sync_deadline = Instant::now() + Duration::from_secs(5);
    while replicas[&follower_id].raft.commit_index() < commit_before {
        assert!(
            Instant::now() < sync_deadline,
            "follower failed to catch up"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_not_found(
        &worker_follower
            .dict_get(dict.object_id, &["fn1"], true)
            .expect_err("follower stale read by worker must be NotFound"),
    );
    assert_eq!(
        auto_follower
            .dict_get(dict.object_id, &["fn1"], true)
            .expect("follower stale read by autoscaler")[0]
            .as_ref()
            .unwrap()
            .value,
        b"v1"
    );

    drop(api_follower);
    drop(worker_follower);
    drop(auto_follower);
    drop(api_leader);
    drop(worker_leader);
    drop(auto_leader);
    drop(replicas);
}

#[test]
fn mtls_reserved_flag_survives_snapshot_restore_and_wal_replay() {
    let dir = TempDir::new("snap-wal-reserved");
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-snap"),
    );
    let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-snap"));
    let auto_cfg = make_client_cfg(&authority, &SvidRole::autoscaler(REGION_US, "as-snap"));
    let worker_cfg = make_client_cfg(&authority, &SvidRole::worker(REGION_US, "w-snap"));

    let wal_path = dir.path().join("data.wal");
    let (reserved_dict_id, reserved_cnt_id, ordinary_dict_id, snap_bytes) = {
        let log = Arc::new(
            LocalWalDataLog::open(&wal_path, DurabilityMode::WalBuffered).expect("open wal"),
        );
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                log,
                Arc::new(MemoryStore::new()),
                Arc::new(SystemClock::new()),
            )
            .expect("open service"),
        );
        let handle =
            DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&svc), Arc::clone(&srv_cfg))
                .expect("bind_tcp_tls")
                .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
                .spawn();
        let addr = tcp_addr(handle.bound_addr());
        let mut api = DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&api_cfg)).unwrap();

        let mut dreq = CreateOrOpenReq::named(ObjectKind::Dict, RESERVED_NS, "functions");
        dreq.durable_default = true;
        let rd = api.create_or_open(&dreq).unwrap();
        api.dict_put(rd.object_id, &[("fn", "v1")], true).unwrap();

        let mut creq = CreateOrOpenReq::named(ObjectKind::Counter, RESERVED_NS, "rev");
        creq.durable_default = true;
        let rc = api.create_or_open(&creq).unwrap();
        api.counter_add(rc.object_id, 5, true).unwrap();

        let mut oreq = CreateOrOpenReq::named(ObjectKind::Dict, "tenant.a", "ord");
        oreq.durable_default = true;
        let od = api.create_or_open(&oreq).unwrap();
        api.dict_put(od.object_id, &[("k", "v")], true).unwrap();

        let snap = svc
            .encode_snapshot(10, LeaderTerm(1))
            .expect("encode_snapshot");
        drop(api);
        handle.shutdown();
        (rd.object_id, rc.object_id, od.object_id, snap)
    };

    // Helper asserting post-recovery enforcement against both snapshot restore and WAL replay.
    let assert_enforced = |svc: Arc<DataService>, phase: &str| {
        let handle = DataServer::bind_tcp_tls("127.0.0.1:0", svc, Arc::clone(&srv_cfg))
            .expect("bind_tcp_tls")
            .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
            .spawn();
        let addr = tcp_addr(handle.bound_addr());
        let mut api = DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&api_cfg)).unwrap();
        let mut autoscaler =
            DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&auto_cfg)).unwrap();
        let mut worker =
            DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&worker_cfg)).unwrap();

        assert_not_found(
            &worker
                .dict_get(reserved_dict_id, &["fn"], false)
                .expect_err(&format!("{phase}: worker dict_get reserved")),
        );
        assert_not_found(
            &worker
                .counter_add(reserved_cnt_id, 1, false)
                .expect_err(&format!("{phase}: worker counter_add reserved")),
        );
        let listed = worker.list_objects("", None).unwrap();
        assert_eq!(
            listed.len(),
            1,
            "{phase}: worker ListObjects('') hides reserved"
        );
        assert_eq!(listed[0].object_id, ordinary_dict_id);

        assert_eq!(
            autoscaler
                .dict_get(reserved_dict_id, &["fn"], false)
                .unwrap()[0]
                .as_ref()
                .unwrap()
                .value,
            b"v1"
        );
        assert_unauthorized_for_role(
            &autoscaler
                .dict_put(reserved_dict_id, &[("fn", "v2")], false)
                .expect_err(&format!("{phase}: autoscaler dict_put reserved")),
            "autoscaler",
            "",
        );

        assert_eq!(api.counter_get(reserved_cnt_id, false).unwrap(), 5);
        drop(worker);
        drop(autoscaler);
        drop(api);
        handle.shutdown();
    };

    // 1. Snapshot restore path (`restore_snapshot_unlocked`).
    let snap_svc = Arc::new(DataService::in_memory());
    snap_svc
        .restore_snapshot(&snap_bytes)
        .expect("restore_snapshot");
    assert_enforced(snap_svc, "snapshot-restore");

    // 2. WAL replay path (`apply_wal_command`).
    let wal_log = Arc::new(
        LocalWalDataLog::open(&wal_path, DurabilityMode::WalBuffered).expect("reopen wal"),
    );
    let wal_svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            wal_log,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("reopen service from wal"),
    );
    assert_enforced(wal_svc, "wal-replay");
}

#[test]
fn mtls_cross_region_sync_and_global_forwarding_in_reserved_namespace() {
    let authority = new_authority();
    let role_us = SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "us-node-1");
    let role_eu = SvidRole::log(REGION_EU, DEFAULT_DATA_SVID_SHARD, "eu-node-1");

    let srv_us_cfg = make_server_cfg(&authority, &role_us);
    let srv_eu_cfg = make_server_cfg(&authority, &role_eu);
    let peer_us_cfg = make_client_cfg(&authority, &role_us);
    let peer_eu_cfg = make_client_cfg(&authority, &role_eu);

    let api_us_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-us"));
    let api_eu_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_EU, "api-eu"));
    let worker_eu_cfg = make_client_cfg(&authority, &SvidRole::worker(REGION_EU, "w-eu"));

    let svc_us = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_name: REGION_US.into(),
                region_id: 1,
                peer_tls_config: Some(peer_us_cfg),
                ..DataServiceConfig::default()
            },
            Arc::new(rvisor_infra_data::LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let srv_us = DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&svc_us), srv_us_cfg)
        .expect("bind us")
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .spawn();
    let addr_us = tcp_addr(srv_us.bound_addr());

    let mut eu_remotes = HashMap::new();
    eu_remotes.insert(REGION_US.into(), addr_us.to_string());
    let svc_eu = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_name: REGION_EU.into(),
                region_id: 2,
                remote_regions: eu_remotes,
                peer_tls_config: Some(peer_eu_cfg),
                ..DataServiceConfig::default()
            },
            Arc::new(rvisor_infra_data::LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let srv_eu = DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&svc_eu), srv_eu_cfg)
        .expect("bind eu")
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .spawn();
    let addr_eu = tcp_addr(srv_eu.bound_addr());

    let mut api_us = DataClient::connect_tcp_tls_default_name(addr_us, api_us_cfg).unwrap();
    let mut api_eu = DataClient::connect_tcp_tls_default_name(addr_eu, api_eu_cfg).unwrap();
    let mut worker_eu = DataClient::connect_tcp_tls_default_name(addr_eu, worker_eu_cfg).unwrap();

    // 1. Cross-region Regional Dict CRDT sync into `rvisor.control` (eu-west -> us-west).
    let mut dreq = CreateOrOpenReq::named(ObjectKind::Dict, RESERVED_NS, "xreg-functions");
    dreq.consistency = Consistency::Regional;
    let d_us = api_us.create_or_open(&dreq).unwrap();
    let d_eu = api_eu.create_or_open(&dreq).unwrap();
    api_eu
        .dict_put(d_eu.object_id, &[("fn-eu", "from-eu-reserved")], false)
        .unwrap();
    svc_eu.sync_cross_region_once();
    let got_us = api_us.dict_get(d_us.object_id, &["fn-eu"], false).unwrap();
    assert_eq!(
        got_us[0].as_ref().map(|v| v.value.as_slice()),
        Some(b"from-eu-reserved".as_slice())
    );

    // 2. Cross-region Regional Counter CRDT sync into `rvisor.control` (eu-west -> us-west).
    let mut creq = CreateOrOpenReq::named(ObjectKind::Counter, RESERVED_NS, "xreg-gen");
    creq.consistency = Consistency::Regional;
    let c_us = api_us.create_or_open(&creq).unwrap();
    let c_eu = api_eu.create_or_open(&creq).unwrap();
    api_eu.counter_add(c_eu.object_id, 13, false).unwrap();
    svc_eu.sync_cross_region_once();
    assert_eq!(api_us.counter_get(c_us.object_id, false).unwrap(), 13);

    // 3. Global Dict in `rvisor.control` homed in `us-west`, written and read via `eu-west`.
    let mut greq = CreateOrOpenReq::named(ObjectKind::Dict, RESERVED_NS, "global-functions");
    greq.consistency = Consistency::Global;
    greq.home_region = REGION_US.into();
    let g_us = api_us.create_or_open(&greq).unwrap();
    let g_eu = api_eu.create_or_open(&greq).unwrap();
    api_eu
        .dict_put(g_eu.object_id, &[("gfn", "forwarded-reserved")], false)
        .unwrap();
    assert_eq!(
        api_us.dict_get(g_us.object_id, &["gfn"], false).unwrap()[0]
            .as_ref()
            .unwrap()
            .value,
        b"forwarded-reserved"
    );
    assert_eq!(
        api_eu.dict_get(g_eu.object_id, &["gfn"], false).unwrap()[0]
            .as_ref()
            .unwrap()
            .value,
        b"forwarded-reserved"
    );

    // 4. `worker` on `eu-west` is still refused locally on `rvisor.control` Global objects.
    assert_not_found(
        &worker_eu
            .dict_get(g_eu.object_id, &["gfn"], false)
            .expect_err("worker eu global read reserved"),
    );

    drop(worker_eu);
    drop(api_eu);
    drop(api_us);
    srv_eu.shutdown();
    srv_us.shutdown();
}

#[test]
fn plaintext_tcp_and_unix_allow_reserved_namespace() {
    // Plaintext TCP
    let tcp_handle = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::new(DataService::in_memory()),
    )
    .expect("bind plain tcp")
    .spawn();
    let mut c_tcp = DataClient::connect(tcp_handle.bound_addr()).expect("connect plain tcp");
    let d = c_tcp
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            RESERVED_NS,
            "local-fn",
        ))
        .expect("plaintext tcp create in reserved ns");
    c_tcp
        .dict_put(d.object_id, &[("k", "v")], false)
        .expect("plaintext tcp put");
    assert_eq!(
        c_tcp.dict_get(d.object_id, &["k"], false).unwrap()[0]
            .as_ref()
            .unwrap()
            .value,
        b"v"
    );
    assert_eq!(c_tcp.list_objects("", None).unwrap().len(), 1);
    drop(c_tcp);
    tcp_handle.shutdown();

    // Plaintext Unix socket
    #[cfg(unix)]
    {
        let dir = TempDir::new("unix-reserved");
        let sock = dir.path().join("data.sock");
        let unix_handle = DataServer::bind(
            ListenEndpoint::Unix(sock.clone()),
            Arc::new(DataService::in_memory()),
        )
        .expect("bind unix")
        .spawn();
        let mut c_unix = DataClient::connect_unix(&sock).expect("connect unix");
        let d = c_unix
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Dict,
                RESERVED_NS,
                "unix-fn",
            ))
            .expect("unix create in reserved ns");
        c_unix
            .dict_put(d.object_id, &[("k", "u")], false)
            .expect("unix put");
        assert_eq!(
            c_unix.dict_get(d.object_id, &["k"], false).unwrap()[0]
                .as_ref()
                .unwrap()
                .value,
            b"u"
        );
        drop(c_unix);
        unix_handle.shutdown();
    }
}
