#![forbid(unsafe_code)]

//! End-to-end mTLS namespace-authorization tests for `rvisor-infra-data` (#1555, #1606 PR 1).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ServerConfig};
use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BinWriter, BoundAddress, Consistency, CounterDeltaSlot, CreateOrOpenReq,
    DEFAULT_DATA_CLIENT_ROLES, DEFAULT_DATA_SVID_SHARD, DataClient, DataError,
    DataRaftPeerMtlsConfig, DataRaftStateMachine, DataServer, DataServerHandle, DataService,
    DataServiceConfig, DictDeltaEntry, DictTxWrite, DurabilityMode, FLAG_DURABLE, JobId,
    ListenEndpoint, LocalWalDataLog, LockMode, ObjectKind, Opcode, RaftDataLog, StatusCode,
    SystemClock,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, RaftPeerMtlsConfig, ReplicatedLog,
    WalDurability,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, DataGrantIssuer,
    DataGrantKeyPair, DataGrantVerifier, PeerPolicy, RotatingSvidStore, SvidId, SvidRole,
    SvidRoleKind, TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config,
    now_unix_secs,
};
use rvisor_protocol::{Attempt, DataGrant, LeaderTerm, PlacementEpoch};

const PROPOSAL_TIMEOUT: Duration = Duration::from_secs(10);
const TRUST_DOMAIN: &str = "rvisor.test";
const REGION_US: &str = "us-west";
const REGION_EU: &str = "eu-west";
const RESERVED_NS: &str = "rvisor.control";

fn temp_dir(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-data-role-rules-{tag}-"))
        .tempdir()
        .expect("create temp dir")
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

fn assert_unauthorized_sync(
    err: &DataError,
    role: &str,
    opcode: Opcode,
    forbidden_substring: &str,
) {
    assert_eq!(
        err.status_code(),
        StatusCode::Unauthorized,
        "expected Unauthorized (status 12), got {err:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains(role),
        "Unauthorized sync message must name role '{role}': {msg}"
    );
    assert!(
        msg.contains(&format!("{opcode:?}")),
        "Unauthorized sync message must name opcode '{opcode:?}': {msg}"
    );
    if !forbidden_substring.is_empty() {
        assert!(
            !msg.contains(forbidden_substring),
            "Unauthorized sync message must not echo object name '{forbidden_substring}': {msg}"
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

fn assert_invalid_argument(err: &DataError) {
    assert_eq!(
        err.status_code(),
        StatusCode::InvalidArgument,
        "expected InvalidArgument (status 2), got {err:?}"
    );
}

#[test]
fn mtls_reserved_namespace_role_rules_all_primitives() {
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

    // 1. `api` creates one named object of each kind in `rvisor.control`, and one ordinary object
    //    in `tenant.app`.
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
    assert_unauthorized_sync(&err, "worker", Opcode::SyncDictDelta, "functions");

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
    assert_unauthorized_sync(&err, "worker", Opcode::SyncCounterDelta, "ctrl-counter");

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
    assert_not_found(
        &worker
            .queue_peek(queue.object_id, None, 10, 64, false)
            .expect_err("worker queue peek"),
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
            .dict_scan(dict.object_id, b"", None, 10, 64, false)
            .expect_err("worker dict scan"),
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

    // 4. `autoscaler` CAN run every pure read opcode on `rvisor.control`, and is refused with
    //    `Unauthorized` on every modifying opcode (including `RingSeek` and named `RingFetch`).
    let as_list = autoscaler
        .list_objects(RESERVED_NS, None)
        .expect("autoscaler list reserved");
    assert_eq!(as_list.len(), 6, "autoscaler sees all 6 reserved objects");
    let as_all = autoscaler
        .list_objects("", None)
        .expect("autoscaler list all");
    assert_eq!(as_all.len(), 7);

    let rf = autoscaler
        .ring_fetch(ring.object_id, "", 0, 10, 4096, 0)
        .expect("autoscaler anonymous ring fetch");
    assert_eq!(rf.items.len(), 1);
    assert_eq!(rf.items[0].payload, b"r0");
    let rs = autoscaler
        .ring_stats(ring.object_id)
        .expect("autoscaler ring stats");
    assert_eq!(rs.len, 1);

    let qs = autoscaler
        .queue_stats(queue.object_id)
        .expect("autoscaler queue stats");
    assert_eq!(qs.queued, 1);
    let qp = autoscaler
        .queue_peek(queue.object_id, None, 10, 64, false)
        .expect("autoscaler queue peek");
    assert_eq!(qp.entries.len(), 1);
    assert_eq!(qp.entries[0].preview, b"q0");

    let dg = autoscaler
        .dict_get(dict.object_id, &["fn-a"], false)
        .expect("autoscaler dict get");
    assert_eq!(dg[0].as_ref().unwrap().value, b"spec-v1");
    let dk = autoscaler
        .dict_keys(dict.object_id, b"", 0, 10, false)
        .expect("autoscaler dict keys");
    assert_eq!(dk.keys.len(), 1);
    let ds = autoscaler
        .dict_scan(dict.object_id, b"", None, 10, 64, false)
        .expect("autoscaler dict scan");
    assert!(ds.done);
    assert_eq!(ds.entries.len(), 1);
    assert_eq!(ds.entries[0].key, b"fn-a");
    assert_eq!(ds.entries[0].preview, b"spec-v1");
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
            .ring_seek(ring.object_id, "as", 0)
            .expect_err("autoscaler ring seek"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .ring_fetch(ring.object_id, "as", 0, 10, 4096, 0)
            .expect_err("autoscaler named ring fetch"),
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
    assert_unauthorized_sync(
        &autoscaler
            .sync_dict_delta(RESERVED_NS, "functions", 2, &[])
            .expect_err("autoscaler sync dict"),
        "autoscaler",
        Opcode::SyncDictDelta,
        "functions",
    );
    assert_unauthorized_sync(
        &autoscaler
            .sync_counter_delta(RESERVED_NS, "ctrl-counter", 2, &[])
            .expect_err("autoscaler sync counter"),
        "autoscaler",
        Opcode::SyncCounterDelta,
        "ctrl-counter",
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

    let t0 = Instant::now();
    assert_unauthorized_for_role(
        &autoscaler
            .ring_fetch(ring.object_id, "as", 0, 1, 4096, 5_000)
            .expect_err("autoscaler named ring_fetch wait"),
        "autoscaler",
        "",
    );
    assert!(t0.elapsed() < max_wait, "autoscaler named RingFetch parked");

    drop(worker);
    drop(autoscaler);
    drop(api);
    handle.shutdown();
}

struct RaftReplica {
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    raft_log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    server: Option<DataServerHandle>,
    client_addr: SocketAddr,
    raft_addr: SocketAddr,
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

fn wait_node_applied(raft: &RaftNode<DataRaftStateMachine>, target: u64, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if raft.applied_index() >= target {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!(
        "timed out waiting for applied_index >= {target} (got {})",
        raft.applied_index()
    );
}

#[test]
fn mtls_three_node_raft_refuses_before_proposal_and_survives_snapshot_install_and_failover() {
    let authority = new_authority();
    let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-raft"));
    let auto_cfg = make_client_cfg(&authority, &SvidRole::autoscaler(REGION_US, "as-raft"));
    let worker_cfg = make_client_cfg(&authority, &SvidRole::worker(REGION_US, "w-raft"));

    let ids: [NodeId; 3] = [1, 2, 3];
    let mut bounds = Vec::with_capacity(3);
    let mut raft_addrs = Vec::with_capacity(3);
    let mut rvdt_cfgs = HashMap::new();
    let mut peer_mtls_cfgs: HashMap<NodeId, RaftPeerMtlsConfig> = HashMap::new();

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
        peer_mtls_cfgs.insert(id, peer_mtls.clone());
        bounds.push((id, bound, peer_mtls));
        rvdt_cfgs.insert(id, rvdt_cfg);
    }

    let cluster_cfg = ClusterConfig::voters_only(raft_addrs.clone());
    let mut replicas: HashMap<NodeId, RaftReplica> = HashMap::new();
    let mut client_addrs = HashMap::new();

    for (id, bound, peer_mtls) in bounds {
        let raft_addr = bound.addr;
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
                raft_addr,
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

    let commit_before = replicas[&leader_id].raft.commit_index();
    let last_before = replicas[&leader_id].raft.last_index();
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

    assert_eq!(
        replicas[&leader_id].raft.commit_index(),
        commit_before,
        "refused calls must not advance commit_index"
    );
    assert_eq!(
        replicas[&leader_id].raft.last_index(),
        last_before,
        "refused calls must not advance last_index"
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
    // One legitimate write lands at commit_before + 1, confirming no uncommitted entry was appended.
    api_leader
        .dict_put(dict.object_id, &[("probe", "ok")], true)
        .expect("probe write");
    assert_eq!(
        replicas[&leader_id].raft.commit_index(),
        commit_before + 1,
        "next valid write must occupy commit_before + 1"
    );
    let commit_after_probe = replicas[&leader_id].raft.commit_index();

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

    wait_node_applied(
        &replicas[&follower_id].raft,
        commit_after_probe,
        Duration::from_secs(10),
    );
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

    // Stop the follower, advance and compact the leader's log, write tail entries, then restart
    // the follower fresh so it MUST catch up via InstallSnapshot over mTLS.
    if let Some(rep) = replicas.get_mut(&follower_id) {
        if let Some(srv) = rep.server.take() {
            srv.shutdown();
        }
        rep.raft.kill();
    }

    for i in 0..16u32 {
        let k = format!("snap-k-{i:02}");
        let v = format!("snap-v-{i:02}");
        api_leader
            .dict_put(dict.object_id, &[(k.as_str(), v.as_str())], true)
            .expect("dict_put before compaction");
    }
    let compact_idx = replicas[&leader_id].raft.applied_index();
    replicas[&leader_id]
        .raft
        .compact_up_to(compact_idx)
        .expect("compact_up_to on leader");
    assert!(
        replicas[&leader_id].raft.snapshot_index() >= compact_idx,
        "leader snapshot_index must advance to >= {compact_idx}"
    );

    for i in 0..3u32 {
        let k = format!("tail-k-{i}");
        let v = format!("tail-v-{i}");
        api_leader
            .dict_put(dict.object_id, &[(k.as_str(), v.as_str())], true)
            .expect("dict_put tail after compaction");
    }
    let tail_idx = replicas[&leader_id].raft.applied_index();

    // Restart the lagging follower with fresh in-memory state at the same Raft address.
    let lagging_raft_addr = replicas[&follower_id].raft_addr;
    let peer_mtls = peer_mtls_cfgs[&follower_id].clone();
    let rebound = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match BoundRaftNode::<DataRaftStateMachine>::bind_with_mtls(
                lagging_raft_addr,
                peer_mtls.clone(),
            ) {
                Ok(b) => break b,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                Err(e) => panic!("rebind follower {follower_id} at {lagging_raft_addr}: {e}"),
            }
        }
    };
    let mut rcfg = RaftConfig::new(
        follower_id,
        cluster_cfg.clone(),
        WalDurability::InMemory,
        None,
    );
    rcfg.heartbeat_interval_ms = 25;
    rcfg.election_timeout_min_ms = 120;
    rcfg.election_timeout_max_ms = 240;
    rcfg.check_quorum_timeout_ms = 500;
    rcfg.default_timeout = PROPOSAL_TIMEOUT;
    rcfg.lease_reads = true;
    rcfg = rcfg.with_peer_mtls(peer_mtls);

    let new_raft = Arc::new(
        RaftNode::spawn(rcfg, DataRaftStateMachine::new(REGION_US, 1), Some(rebound))
            .expect("respawn lagging follower"),
    );
    let new_raft_log = Arc::new(
        RaftDataLog::from_node(Arc::clone(&new_raft)).with_proposal_timeout(PROPOSAL_TIMEOUT),
    );
    let new_svc = Arc::new(
        DataService::with_raft_log(
            DataServiceConfig {
                region_name: REGION_US.into(),
                region_id: 1,
                ..DataServiceConfig::default()
            },
            Arc::clone(&new_raft_log),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("reopen follower DataService"),
    );
    let new_server =
        DataServer::bind_tcp_tls("127.0.0.1:0", new_svc, Arc::clone(&rvdt_cfgs[&follower_id]))
            .expect("rebind follower rvdt")
            .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
            .spawn();
    let installed_follower_addr = tcp_addr(new_server.bound_addr());
    client_addrs.insert(follower_id, installed_follower_addr.to_string());
    replicas.insert(
        follower_id,
        RaftReplica {
            raft: new_raft,
            raft_log: new_raft_log,
            server: Some(new_server),
            client_addr: installed_follower_addr,
            raft_addr: lagging_raft_addr,
        },
    );
    for rep in replicas.values() {
        for (&pid, addr) in &client_addrs {
            rep.raft_log.set_peer_addr(pid, addr.clone());
        }
    }

    // Wait by condition for snapshot install and tail catch-up on the restarted follower.
    let snap_deadline = Instant::now() + Duration::from_secs(20);
    while replicas[&follower_id].raft.snapshot_index() < compact_idx
        || replicas[&follower_id].raft.applied_index() < tail_idx
    {
        assert!(
            Instant::now() < snap_deadline,
            "restarted follower did not install snapshot and apply tail (snap={}, applied={}, want snap>={compact_idx}, applied>={tail_idx})",
            replicas[&follower_id].raft.snapshot_index(),
            replicas[&follower_id].raft.applied_index()
        );
        thread::sleep(Duration::from_millis(15));
    }

    // Installed follower under FLAG_STALE_OK must still refuse worker and allow autoscaler.
    let mut worker_installed =
        DataClient::connect_tcp_tls_default_name(installed_follower_addr, Arc::clone(&worker_cfg))
            .expect("worker installed follower");
    let mut auto_installed =
        DataClient::connect_tcp_tls_default_name(installed_follower_addr, Arc::clone(&auto_cfg))
            .expect("autoscaler installed follower");
    assert_not_found(
        &worker_installed
            .dict_get(dict.object_id, &["snap-k-15"], true)
            .expect_err("installed follower stale read by worker must be NotFound"),
    );
    assert_eq!(
        auto_installed
            .dict_get(dict.object_id, &["snap-k-15"], true)
            .expect("installed follower stale read by autoscaler")[0]
            .as_ref()
            .unwrap()
            .value,
        b"snap-v-15"
    );
    drop(worker_installed);
    drop(auto_installed);
    drop(api_leader);
    drop(worker_leader);
    drop(auto_leader);

    // Transfer leadership to the snapshot-installed follower.
    replicas[&leader_id]
        .raft
        .transfer_leadership(Some(follower_id), Duration::from_secs(15))
        .expect("transfer_leadership to snapshot-installed follower");
    let new_leader_id = wait_for_raft_leader(&replicas, Duration::from_secs(15), Some(leader_id));
    assert_eq!(
        new_leader_id, follower_id,
        "planned transfer should promote the snapshot-installed follower"
    );

    let new_leader_addr = replicas[&new_leader_id].client_addr;
    let mut api_new =
        DataClient::connect_tcp_tls_default_name(new_leader_addr, Arc::clone(&api_cfg))
            .expect("api new leader");
    let mut worker_new =
        DataClient::connect_tcp_tls_default_name(new_leader_addr, Arc::clone(&worker_cfg))
            .expect("worker new leader");
    let mut auto_new =
        DataClient::connect_tcp_tls_default_name(new_leader_addr, Arc::clone(&auto_cfg))
            .expect("autoscaler new leader");

    let commit_new_before = replicas[&new_leader_id].raft.commit_index();
    let last_new_before = replicas[&new_leader_id].raft.last_index();

    assert_not_found(
        &worker_new
            .dict_get(dict.object_id, &["tail-k-2"], false)
            .expect_err("new leader worker dict_get"),
    );
    assert_not_found(
        &worker_new
            .dict_put(dict.object_id, &[("tail-k-2", "bad")], true)
            .expect_err("new leader worker dict_put"),
    );
    assert!(!worker_new.delete_object(dict.object_id).unwrap());
    assert_unauthorized_for_role(
        &auto_new
            .dict_put(dict.object_id, &[("tail-k-2", "bad-as")], true)
            .expect_err("new leader autoscaler dict_put"),
        "autoscaler",
        "",
    );

    assert_eq!(
        replicas[&new_leader_id].raft.commit_index(),
        commit_new_before,
        "refusals on new leader must not move commit_index"
    );
    assert_eq!(
        replicas[&new_leader_id].raft.last_index(),
        last_new_before,
        "refusals on new leader must not move last_index"
    );

    // Next valid write on the new leader occupies commit_new_before + 1.
    api_new
        .dict_put(dict.object_id, &[("post-failover", "ok")], true)
        .expect("api write on new leader");
    assert_eq!(
        replicas[&new_leader_id].raft.commit_index(),
        commit_new_before + 1,
        "first valid write on new leader must land at commit_new_before + 1"
    );
    assert_eq!(
        api_new
            .dict_get(dict.object_id, &["tail-k-2", "post-failover"], false)
            .unwrap()
            .into_iter()
            .map(|e| e.unwrap().value)
            .collect::<Vec<_>>(),
        vec![b"tail-v-2".to_vec(), b"ok".to_vec()]
    );

    drop(api_new);
    drop(worker_new);
    drop(auto_new);
    drop(replicas);
}

#[test]
fn mtls_reserved_flag_survives_snapshot_restore_and_wal_replay() {
    let dir = temp_dir("snap-wal-reserved");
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
        let dir = temp_dir("unix-reserved");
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

#[test]
fn ephemeral_create_in_reserved_namespace_refused_for_every_caller() {
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-eph"),
    );
    let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-eph"));
    let peer_cfg = make_client_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "peer-eph"),
    );
    let worker_cfg = make_client_cfg(&authority, &SvidRole::worker(REGION_US, "w-eph"));

    let svc = Arc::new(DataService::in_memory());
    let tls_handle = DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&svc), srv_cfg)
        .expect("bind_tcp_tls")
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .spawn();
    let plain_handle = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind plain")
        .spawn();

    let tls_addr = tcp_addr(tls_handle.bound_addr());
    let mut api = DataClient::connect_tcp_tls_default_name(tls_addr, api_cfg).expect("api");
    let mut peer = DataClient::connect_tcp_tls_default_name(tls_addr, peer_cfg).expect("peer");
    let mut worker =
        DataClient::connect_tcp_tls_default_name(tls_addr, worker_cfg).expect("worker");
    let mut plain = DataClient::connect(plain_handle.bound_addr()).expect("plain");

    let (sid, _) = api.open_session(60_000, "eph-test").expect("open session");

    for (label, client) in [
        ("api", &mut api),
        ("peer-data-node", &mut peer),
        ("plaintext", &mut plain),
    ] {
        for session_id in [sid, 0] {
            let err = client
                .create_or_open(&CreateOrOpenReq::ephemeral(
                    ObjectKind::Dict,
                    RESERVED_NS,
                    session_id,
                ))
                .expect_err(&format!(
                    "{label} ephemeral create (sid={session_id}) must fail"
                ));
            assert_invalid_argument(&err);
        }
    }

    // Role rule runs before the ephemeral rule: worker gets Unauthorized.
    for session_id in [sid, 0] {
        assert_unauthorized_for_role(
            &worker
                .create_or_open(&CreateOrOpenReq::ephemeral(
                    ObjectKind::Dict,
                    RESERVED_NS,
                    session_id,
                ))
                .expect_err("worker ephemeral create must be Unauthorized"),
            "worker",
            "",
        );
    }

    // Named create in reserved namespace still works, and ephemeral create in an ordinary
    // namespace still works.
    let named = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            RESERVED_NS,
            "named-ok",
        ))
        .expect("named reserved create");
    assert!(named.created);
    let ord_eph = api
        .create_or_open(&CreateOrOpenReq::ephemeral(
            ObjectKind::Dict,
            "tenant.app",
            sid,
        ))
        .expect("ordinary ephemeral create");
    assert!(ord_eph.created);

    drop(plain);
    drop(worker);
    drop(peer);
    drop(api);
    plain_handle.shutdown();
    tls_handle.shutdown();
}

#[test]
fn session_bound_lock_holder_in_reserved_namespace_refused_for_every_caller() {
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-lock"),
    );
    let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-lock"));
    let auto_cfg = make_client_cfg(&authority, &SvidRole::autoscaler(REGION_US, "as-lock"));
    let peer_cfg = make_client_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "peer-lock"),
    );
    let worker_cfg = make_client_cfg(&authority, &SvidRole::worker(REGION_US, "w-lock"));

    let svc = Arc::new(DataService::in_memory());
    let tls_handle = DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&svc), srv_cfg)
        .expect("bind_tcp_tls")
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .spawn();
    let plain_handle = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind plain")
        .spawn();

    let tls_addr = tcp_addr(tls_handle.bound_addr());
    let mut api = DataClient::connect_tcp_tls_default_name(tls_addr, api_cfg).expect("api");
    let mut autoscaler =
        DataClient::connect_tcp_tls_default_name(tls_addr, auto_cfg).expect("autoscaler");
    let mut peer = DataClient::connect_tcp_tls_default_name(tls_addr, peer_cfg).expect("peer");
    let mut worker =
        DataClient::connect_tcp_tls_default_name(tls_addr, worker_cfg).expect("worker");
    let mut plain = DataClient::connect(plain_handle.bound_addr()).expect("plain");

    let (sid, _) = api.open_session(60_000, "lock-test").expect("open session");
    let res_lock = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            RESERVED_NS,
            "res-lock",
        ))
        .expect("create reserved lock");
    let res_rlock = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::RLock,
            RESERVED_NS,
            "res-rlock",
        ))
        .expect("create reserved rlock");
    let res_rwlock = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::RWLock,
            RESERVED_NS,
            "res-rwlock",
        ))
        .expect("create reserved rwlock");
    let ord_lock = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "tenant.app",
            "ord-lock",
        ))
        .expect("create ordinary lock");

    let bare_holder = format!("session:{sid}");
    let suffixed_holder = format!("session:{sid}:x");
    let nonexistent_bare = "session:999999";
    let nonexistent_suffixed = "session:999999:x";

    for (label, client) in [
        ("api", &mut api),
        ("peer-data-node", &mut peer),
        ("plaintext", &mut plain),
    ] {
        for holder in [&bare_holder, &suffixed_holder] {
            for (lock_id, mode) in [
                (res_lock.object_id, LockMode::Exclusive),
                (res_rlock.object_id, LockMode::Reentrant),
                (res_rwlock.object_id, LockMode::Exclusive),
                (res_rwlock.object_id, LockMode::Shared),
            ] {
                let err = client
                    .lock_acquire(lock_id, holder, mode, 30_000, 0)
                    .expect_err(&format!(
                        "{label} session-bound acquire ({holder}) on reserved lock must fail"
                    ));
                assert_invalid_argument(&err);
            }
        }

        // LockRenew and LockRelease with a session-bound holder_id (even for a nonexistent
        // session id) must return InvalidArgument BEFORE session lookup (NotFound).
        for holder in [nonexistent_bare, nonexistent_suffixed] {
            for lock_id in [
                res_lock.object_id,
                res_rlock.object_id,
                res_rwlock.object_id,
            ] {
                let err = client
                    .lock_renew(lock_id, holder, 1, 30_000)
                    .expect_err(&format!(
                        "{label} session-bound renew ({holder}) on reserved lock must fail"
                    ));
                assert_invalid_argument(&err);
                let err = client.lock_release(lock_id, holder, 1).expect_err(&format!(
                    "{label} session-bound release ({holder}) on reserved lock must fail"
                ));
                assert_invalid_argument(&err);
            }
        }
    }

    // Role rule runs before the session-bound holder check.
    assert_not_found(
        &worker
            .lock_acquire(
                res_lock.object_id,
                &bare_holder,
                LockMode::Exclusive,
                30_000,
                0,
            )
            .expect_err("worker lock acquire must be NotFound"),
    );
    assert_unauthorized_for_role(
        &autoscaler
            .lock_acquire(
                res_lock.object_id,
                &bare_holder,
                LockMode::Exclusive,
                30_000,
                0,
            )
            .expect_err("autoscaler lock acquire must be Unauthorized"),
        "autoscaler",
        "",
    );

    // Ordinary holder_id and near-session holder IDs (`session:01`, `session:+1`, `Session:1`)
    // are treated as ordinary non-session holders and accepted on reserved locks.
    for holder in ["controller-1", "session:01", "session:+1", "Session:1"] {
        let grant = api
            .lock_acquire(res_lock.object_id, holder, LockMode::Exclusive, 30_000, 0)
            .unwrap_or_else(|e| {
                panic!("ordinary/near-session holder {holder} must succeed: {e:?}")
            });
        assert_eq!(
            api.lock_release(res_lock.object_id, holder, grant.fencing_token)
                .unwrap_or_else(|e| panic!("release {holder} must succeed: {e:?}")),
            0
        );
    }

    // Session-bound holders still work in an ordinary namespace.
    let g1 = api
        .lock_acquire(
            ord_lock.object_id,
            &bare_holder,
            LockMode::Exclusive,
            30_000,
            0,
        )
        .expect("bare session holder on ordinary lock");
    assert_eq!(
        api.lock_release(ord_lock.object_id, &bare_holder, g1.fencing_token)
            .expect("release bare session holder"),
        0
    );
    let g2 = api
        .lock_acquire(
            ord_lock.object_id,
            &suffixed_holder,
            LockMode::Exclusive,
            30_000,
            0,
        )
        .expect("suffixed session holder on ordinary lock");
    assert_eq!(
        api.lock_release(ord_lock.object_id, &suffixed_holder, g2.fencing_token)
            .expect("release suffixed session holder"),
        0
    );

    drop(plain);
    drop(worker);
    drop(peer);
    drop(autoscaler);
    drop(api);
    plain_handle.shutdown();
    tls_handle.shutdown();
}

#[test]
fn worker_session_heartbeat_attach_close_and_fenced_supersede_leave_reserved_objects_unchanged() {
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-sess"),
    );
    let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-sess"));
    let worker_cfg = make_client_cfg(&authority, &SvidRole::worker(REGION_US, "w-sess"));

    let handle =
        DataServer::bind_tcp_tls("127.0.0.1:0", Arc::new(DataService::in_memory()), srv_cfg)
            .expect("bind_tcp_tls")
            .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
            .spawn();
    let addr = tcp_addr(handle.bound_addr());

    let mut api = DataClient::connect_tcp_tls_default_name(addr, api_cfg).expect("api");
    let mut worker = DataClient::connect_tcp_tls_default_name(addr, worker_cfg).expect("worker");

    let job_id = JobId {
        shard: 1,
        sequence: 42,
    };
    let (api_sid, _) = api.open_session(60_000, "api-plain").expect("api session");
    let (api_fenced_sid, _) = api
        .session_open_fenced(60_000, job_id, 1, 1)
        .expect("api fenced session");

    let dict = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            RESERVED_NS,
            "state",
        ))
        .expect("create reserved dict");
    api.dict_put(dict.object_id, &[("k1", "v1"), ("k2", "v2")], false)
        .expect("dict put");
    let dict_before = api
        .dict_get(dict.object_id, &["k1", "k2"], false)
        .expect("dict get before");

    let counter = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            RESERVED_NS,
            "seq",
        ))
        .expect("create reserved counter");
    api.counter_add(counter.object_id, 123, false)
        .expect("counter add");

    let lock = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            RESERVED_NS,
            "leader",
        ))
        .expect("create reserved lock");
    let lock_grant = api
        .lock_acquire(lock.object_id, "api-owner", LockMode::Exclusive, 60_000, 0)
        .expect("acquire reserved lock");
    let lock_before = api
        .lock_check(lock.object_id, "api-owner", lock_grant.fencing_token)
        .expect("lock check before");

    // Worker exercises every session operation against api's sessions.
    let _ = worker
        .heartbeat_session(api_sid, u64::MAX / 2)
        .expect("worker heartbeat api session");
    let ord_eph = worker
        .create_or_open(&CreateOrOpenReq::ephemeral(
            ObjectKind::Dict,
            "tenant.app",
            api_sid,
        ))
        .expect("worker attach ordinary ephemeral to api session");
    assert_eq!(
        worker
            .close_session(api_sid)
            .expect("worker close api session"),
        1,
        "only the ordinary ephemeral object is reaped"
    );
    assert_not_found(
        &worker
            .dict_get(ord_eph.object_id, &["x"], false)
            .expect_err("ordinary ephemeral reaped on close"),
    );

    let _ = worker
        .session_open_fenced(60_000, job_id, 1, 2)
        .expect("worker fenced-supersede api session");
    let _ = worker.close_session(api_fenced_sid);

    let dict_after = api
        .dict_get(dict.object_id, &["k1", "k2"], false)
        .expect("dict get after");
    assert_eq!(dict_after.len(), dict_before.len());
    for (a, b) in dict_after.iter().zip(dict_before.iter()) {
        let a = a.as_ref().expect("entry after");
        let b = b.as_ref().expect("entry before");
        assert_eq!(a.value, b.value);
        assert_eq!(a.version, b.version);
    }
    assert_eq!(
        api.counter_get(counter.object_id, false)
            .expect("counter after"),
        123
    );
    let lock_after = api
        .lock_check(lock.object_id, "api-owner", lock_grant.fencing_token)
        .expect("lock check after");
    assert_eq!(lock_after.fencing_token, lock_before.fencing_token);
    assert_eq!(lock_after.expires_at_ms, lock_before.expires_at_ms);
    assert_eq!(lock_after.reentrant_depth, lock_before.reentrant_depth);

    drop(worker);
    drop(api);
    handle.shutdown();
}

#[test]
fn bind_tcp_tls_fails_closed_without_with_tls_peer_identity() {
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-default"),
    );
    let log_data_cfg = make_client_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "peer-shard-data"),
    );
    let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-default"));

    // 1. Without `with_tls_peer_identity`: a `log` peer on shard `"data"` is NOT classified as
    //    a data node and is refused on `rvisor.control`.
    let handle_closed = DataServer::bind_tcp_tls(
        "127.0.0.1:0",
        Arc::new(DataService::in_memory()),
        Arc::clone(&srv_cfg),
    )
    .expect("bind_tcp_tls without with_tls_peer_identity")
    .spawn();
    let closed_addr = tcp_addr(handle_closed.bound_addr());

    let mut api_closed =
        DataClient::connect_tcp_tls_default_name(closed_addr, Arc::clone(&api_cfg))
            .expect("api closed");
    let mut log_closed =
        DataClient::connect_tcp_tls_default_name(closed_addr, Arc::clone(&log_data_cfg))
            .expect("log closed");

    let dict = api_closed
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            RESERVED_NS,
            "closed-dict",
        ))
        .expect("api create on closed server");
    assert_unauthorized_for_role(
        &log_closed
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Dict,
                RESERVED_NS,
                "blocked",
            ))
            .expect_err("log peer on shard data must be refused without with_tls_peer_identity"),
        "log",
        "blocked",
    );
    assert_not_found(
        &log_closed
            .dict_get(dict.object_id, &["k"], false)
            .expect_err("log peer by id must get NotFound without with_tls_peer_identity"),
    );

    drop(log_closed);
    drop(api_closed);
    handle_closed.shutdown();

    // 2. With `with_tls_peer_identity`: the same `log` peer on shard `"data"` IS a data node.
    let handle_open =
        DataServer::bind_tcp_tls("127.0.0.1:0", Arc::new(DataService::in_memory()), srv_cfg)
            .expect("bind_tcp_tls with with_tls_peer_identity")
            .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
            .spawn();
    let open_addr = tcp_addr(handle_open.bound_addr());
    let mut log_open =
        DataClient::connect_tcp_tls_default_name(open_addr, log_data_cfg).expect("log open");
    let peer_dict = log_open
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            RESERVED_NS,
            "peer-ok",
        ))
        .expect("configured data-node peer can create in reserved ns");
    log_open
        .dict_put(peer_dict.object_id, &[("p", "1")], false)
        .expect("configured data-node peer can write in reserved ns");

    drop(log_open);
    handle_open.shutdown();
}

#[test]
fn autoscaler_cannot_move_reserved_ring_cursors_but_anonymous_fetch_works() {
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-ring"),
    );
    let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-ring"));
    let auto_cfg = make_client_cfg(&authority, &SvidRole::autoscaler(REGION_US, "as-ring"));

    let svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                blob_spill_threshold: 64,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open service with 64-byte spill threshold"),
    );
    let handle = DataServer::bind_tcp_tls("127.0.0.1:0", svc, srv_cfg)
        .expect("bind_tcp_tls")
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .spawn();
    let addr = tcp_addr(handle.bound_addr());

    let mut api =
        DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&api_cfg)).expect("api");
    let mut autoscaler =
        DataClient::connect_tcp_tls_default_name(addr, auto_cfg).expect("autoscaler");

    let ring = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Ring,
            RESERVED_NS,
            "events",
        ))
        .expect("create reserved ring");
    api.ring_append_batch(ring.object_id, &[b"e0", b"e1", b"e2", b"e3"], false)
        .expect("append 4 entries");

    // `api` advances reader "ctrl" past the first entry (seq 0 -> cursor moves to 1).
    let first = api
        .ring_fetch(ring.object_id, "ctrl", u64::MAX, 1, 4096, 0)
        .expect("api initial fetch");
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.items[0].payload, b"e0");

    // `autoscaler` cannot seek or fetch with any non-empty reader_id.
    assert_unauthorized_for_role(
        &autoscaler
            .ring_seek(ring.object_id, "ctrl", 3)
            .expect_err("autoscaler ring_seek must be Unauthorized"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .ring_fetch(ring.object_id, "ctrl", u64::MAX, 10, 4096, 0)
            .expect_err("autoscaler named ring_fetch must be Unauthorized"),
        "autoscaler",
        "",
    );
    assert_unauthorized_for_role(
        &autoscaler
            .ring_fetch(ring.object_id, "as-own-cursor", 0, 10, 4096, 0)
            .expect_err("autoscaler own reader_id ring_fetch must be Unauthorized"),
        "autoscaler",
        "",
    );

    // `autoscaler` CAN read with an empty reader_id and explicit from_seq (and from_seq = u64::MAX).
    let anon = autoscaler
        .ring_fetch(ring.object_id, "", 1, 2, 4096, 0)
        .expect("autoscaler anonymous ring_fetch explicit from_seq");
    assert_eq!(
        anon.items
            .iter()
            .map(|i| i.payload.as_slice())
            .collect::<Vec<_>>(),
        vec![b"e1".as_slice(), b"e2".as_slice()]
    );
    let anon_all = autoscaler
        .ring_fetch(ring.object_id, "", u64::MAX, 10, 4096, 0)
        .expect("autoscaler anonymous ring_fetch u64::MAX");
    assert_eq!(anon_all.items.len(), 4);
    assert_eq!(anon_all.items[0].payload, b"e0");

    // `autoscaler` CAN read spilled-to-blob entries (> 64 bytes) with empty reader_id.
    let spilled_payload = vec![b'S'; 128];
    let spilled_resp = api
        .ring_append_batch(ring.object_id, &[spilled_payload.as_slice()], false)
        .expect("append spilled ring entry");
    let spilled_seq = spilled_resp.first_seq;
    let anon_spilled = autoscaler
        .ring_fetch(ring.object_id, "", spilled_seq, 1, 4096, 0)
        .expect("autoscaler anonymous ring_fetch on spilled entry");
    assert_eq!(anon_spilled.items.len(), 1);
    assert_eq!(anon_spilled.items[0].payload, spilled_payload);

    // `autoscaler` CAN park on the long-poll wait path with empty reader_id and receive
    // newly appended entries.
    let wait_from_seq = spilled_seq + 1;
    let ring_id = ring.object_id;
    let writer_cfg = Arc::clone(&api_cfg);
    let writer = thread::spawn(move || {
        let mut api2 = DataClient::connect_tcp_tls_default_name(addr, writer_cfg).expect("api2");
        thread::sleep(Duration::from_millis(30));
        api2.ring_append_batch(ring_id, &[b"parked-event"], false)
            .expect("append parked event");
    });
    let anon_parked = autoscaler
        .ring_fetch(ring.object_id, "", wait_from_seq, 4, 4096, 2_000)
        .expect("autoscaler anonymous ring_fetch parked wait");
    writer.join().expect("writer thread");
    assert_eq!(anon_parked.items.len(), 1);
    assert_eq!(anon_parked.items[0].payload, b"parked-event");

    // `api`'s cursor for "ctrl" is completely unchanged: its next fetch starts at e1.
    let next = api
        .ring_fetch(ring.object_id, "ctrl", u64::MAX, 2, 4096, 0)
        .expect("api follow-up fetch");
    assert_eq!(
        next.items
            .iter()
            .map(|i| i.payload.as_slice())
            .collect::<Vec<_>>(),
        vec![b"e1".as_slice(), b"e2".as_slice()]
    );

    drop(autoscaler);
    drop(api);
    handle.shutdown();
}

#[test]
fn list_objects_kind_filter_and_auth_precedence() {
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-list"),
    );
    let api_cfg = make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-list"));
    let auto_cfg = make_client_cfg(&authority, &SvidRole::autoscaler(REGION_US, "as-list"));
    let worker_cfg = make_client_cfg(&authority, &SvidRole::worker(REGION_US, "w-list"));

    let handle =
        DataServer::bind_tcp_tls("127.0.0.1:0", Arc::new(DataService::in_memory()), srv_cfg)
            .expect("bind_tcp_tls")
            .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
            .spawn();
    let addr = tcp_addr(handle.bound_addr());

    let mut api = DataClient::connect_tcp_tls_default_name(addr, api_cfg).expect("api");
    let mut autoscaler =
        DataClient::connect_tcp_tls_default_name(addr, auto_cfg).expect("autoscaler");
    let mut worker = DataClient::connect_tcp_tls_default_name(addr, worker_cfg).expect("worker");

    let res_dict = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            RESERVED_NS,
            "res-dict",
        ))
        .expect("create reserved dict");
    let res_counter = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            RESERVED_NS,
            "res-counter",
        ))
        .expect("create reserved counter");
    let ord_dict = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant.app",
            "ord-dict",
        ))
        .expect("create ordinary dict");
    let _ord_counter = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "tenant.app",
            "ord-counter",
        ))
        .expect("create ordinary counter");

    // Global list with kind_filter = Dict: api & autoscaler see both dicts, worker sees only ordinary.
    for (label, client) in [("api", &mut api), ("autoscaler", &mut autoscaler)] {
        let dicts = client
            .list_objects("", Some(ObjectKind::Dict))
            .expect("list dicts");
        let ids: Vec<u64> = dicts.iter().map(|o| o.object_id).collect();
        assert_eq!(ids.len(), 2, "{label} should see 2 dicts: {dicts:?}");
        assert!(ids.contains(&res_dict.object_id));
        assert!(ids.contains(&ord_dict.object_id));
    }
    let worker_dicts = worker
        .list_objects("", Some(ObjectKind::Dict))
        .expect("worker list dicts");
    assert_eq!(worker_dicts.len(), 1);
    assert_eq!(worker_dicts[0].object_id, ord_dict.object_id);

    // Reserved-namespace list with kind_filter = Counter: api & autoscaler see reserved counter,
    // worker is refused with Unauthorized.
    for client in [&mut api, &mut autoscaler] {
        let counters = client
            .list_objects(RESERVED_NS, Some(ObjectKind::Counter))
            .expect("list reserved counters");
        assert_eq!(counters.len(), 1);
        assert_eq!(counters[0].object_id, res_counter.object_id);
    }
    assert_unauthorized_for_role(
        &worker
            .list_objects(RESERVED_NS, Some(ObjectKind::Counter))
            .expect_err("worker list reserved counters"),
        "worker",
        "res-counter",
    );

    // Invalid kind_filter (255) on reserved namespace: refused role (`worker`) must get
    // Unauthorized BEFORE filter validation (InvalidArgument), while permitted role (`api`)
    // reaches filter validation and gets InvalidArgument.
    let mut bad_filter_payload = BinWriter::with_capacity(32);
    bad_filter_payload.write_str(RESERVED_NS);
    bad_filter_payload.write_u8(255);

    worker
        .send_pipelined(Opcode::ListObjects, 0, bad_filter_payload.as_slice())
        .expect("send bad filter worker");
    worker.flush().expect("flush worker");
    assert_unauthorized_for_role(
        &worker
            .recv_raw()
            .expect_err("worker bad filter on reserved ns must be Unauthorized"),
        "worker",
        "",
    );

    api.send_pipelined(Opcode::ListObjects, 0, bad_filter_payload.as_slice())
        .expect("send bad filter api");
    api.flush().expect("flush api");
    assert_invalid_argument(
        &api.recv_raw()
            .expect_err("api bad filter on reserved ns must be InvalidArgument"),
    );

    drop(worker);
    drop(autoscaler);
    drop(api);
    handle.shutdown();
}

#[test]
fn blob_roots_answers_api_and_data_nodes_only_on_mtls() {
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-roots"),
    );
    let handle =
        DataServer::bind_tcp_tls("127.0.0.1:0", Arc::new(DataService::in_memory()), srv_cfg)
            .expect("bind_tcp_tls")
            .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
            .spawn();
    let addr = tcp_addr(handle.bound_addr());
    let connect = |role: &SvidRole| {
        DataClient::connect_tcp_tls_default_name(addr, make_client_cfg(&authority, role))
            .expect("connect")
    };

    connect(&SvidRole::api(REGION_US, "api-roots"))
        .blob_roots(16)
        .expect("api may list blob roots");
    connect(&SvidRole::log(
        REGION_US,
        DEFAULT_DATA_SVID_SHARD,
        "peer-roots",
    ))
    .blob_roots(16)
    .expect("a peer data node may list blob roots");

    for (role, name) in [
        (SvidRole::worker(REGION_US, "w-roots"), "worker"),
        (SvidRole::autoscaler(REGION_US, "as-roots"), "autoscaler"),
        (SvidRole::log(REGION_US, "0", "log-roots"), "log"),
    ] {
        let err = connect(&role)
            .blob_roots(16)
            .expect_err("BlobRoots must be refused");
        assert_eq!(
            err.status_code(),
            StatusCode::Unauthorized,
            "{name}: {err:?}"
        );
        assert!(err.to_string().contains(name), "{name}: {err}");
    }

    handle.shutdown();

    let plain = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::new(DataService::in_memory()),
    )
    .expect("bind plain")
    .spawn();
    DataClient::connect(plain.bound_addr())
        .expect("connect plain")
        .blob_roots(16)
        .expect("a listener without TLS applies no check");
    plain.shutdown();
}

#[test]
fn open_object_and_object_scan_role_rules_on_mtls() {
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-scan-roles"),
    );
    let handle =
        DataServer::bind_tcp_tls("127.0.0.1:0", Arc::new(DataService::in_memory()), srv_cfg)
            .expect("bind_tcp_tls")
            .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
            .spawn();
    let addr = tcp_addr(handle.bound_addr());
    let connect = |role: &SvidRole| {
        DataClient::connect_tcp_tls_default_name(addr, make_client_cfg(&authority, role))
            .expect("connect")
    };

    // Seed one object in reserved namespace `rvisor.control` and one in ordinary `tenant-a`.
    let mut api = connect(&SvidRole::api(REGION_US, "api-1"));
    let ctrl_dict = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            RESERVED_NS,
            "secret-ctrl-dict",
        ))
        .expect("api creates in rvisor.control");
    let tenant_dict = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant-a",
            "app-dict",
        ))
        .expect("api creates in tenant-a");

    // In `rvisor.control`: `api` and `autoscaler` may OpenObject and ObjectScan.
    for role in [
        SvidRole::api(REGION_US, "api-2"),
        SvidRole::autoscaler(REGION_US, "as-1"),
    ] {
        let mut cli = connect(&role);
        let opened = cli
            .open_object(RESERVED_NS, "secret-ctrl-dict", Some(ObjectKind::Dict))
            .expect("api/autoscaler may open_object in rvisor.control");
        assert_eq!(opened.object_id, ctrl_dict.object_id);
        assert!(!opened.created);

        let scan = cli
            .object_scan(RESERVED_NS, None, "", None, 10)
            .expect("api/autoscaler may object_scan in rvisor.control");
        assert!(scan.done);
        assert_eq!(scan.entries.len(), 1);
        assert_eq!(scan.entries[0].object_id, ctrl_dict.object_id);
    }

    // In `rvisor.control`: `worker` gets Unauthorized for both OpenObject and ObjectScan
    // (including for nonexistent names; error must not echo the object name).
    let mut worker = connect(&SvidRole::worker(REGION_US, "w-1"));
    let err_open = worker
        .open_object(RESERVED_NS, "secret-ctrl-dict", None)
        .expect_err("worker open_object in rvisor.control must fail");
    assert_unauthorized_for_role(&err_open, "worker", "secret-ctrl-dict");

    let err_open_missing = worker
        .open_object(RESERVED_NS, "no-such-obj", None)
        .expect_err("worker open_object missing in rvisor.control must fail Unauthorized");
    assert_unauthorized_for_role(&err_open_missing, "worker", "no-such-obj");

    let err_scan = worker
        .object_scan(RESERVED_NS, None, "", None, 10)
        .expect_err("worker object_scan in rvisor.control must fail");
    assert_unauthorized_for_role(&err_scan, "worker", "secret-ctrl-dict");

    // In an ordinary namespace (`tenant-a`): every admitted role may OpenObject and ObjectScan.
    let all_roles = [
        SvidRole::api(REGION_US, "api-3"),
        SvidRole::autoscaler(REGION_US, "as-2"),
        SvidRole::worker(REGION_US, "w-2"),
        SvidRole::switch(REGION_US, "sw-1"),
        SvidRole::edge(REGION_US, "edge-1"),
        SvidRole::scheduler(REGION_US, "sched-1"),
        SvidRole::log(REGION_US, "0", "log-1"),
        SvidRole::membership(REGION_US, "mem-1"),
    ];
    for role in &all_roles {
        let mut cli = connect(role);
        let opened = cli
            .open_object("tenant-a", "app-dict", None)
            .expect("ordinary namespace open_object allowed");
        assert_eq!(opened.object_id, tenant_dict.object_id);
        let scan = cli
            .object_scan("tenant-a", None, "", None, 10)
            .expect("ordinary namespace object_scan allowed");
        assert!(scan.done);
        assert_eq!(scan.entries.len(), 1);
        assert_eq!(scan.entries[0].object_id, tenant_dict.object_id);
    }

    // A Future in `rvisor.control`: a role that may only read there gets no write token.
    let ctrl_fut = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Future,
            RESERVED_NS,
            "secret-fut",
        ))
        .expect("api creates a future in rvisor.control");
    assert_ne!(ctrl_fut.read_token, 0);
    assert_ne!(ctrl_fut.write_token, 0);
    let by_api = connect(&SvidRole::api(REGION_US, "api-4"))
        .open_object(RESERVED_NS, "secret-fut", None)
        .expect("api opens the future");
    assert_eq!(by_api.read_token, ctrl_fut.read_token);
    assert_eq!(by_api.write_token, ctrl_fut.write_token);
    let by_autoscaler = connect(&SvidRole::autoscaler(REGION_US, "as-3"))
        .open_object(RESERVED_NS, "secret-fut", None)
        .expect("autoscaler opens the future");
    assert_eq!(by_autoscaler.read_token, ctrl_fut.read_token);
    assert_eq!(by_autoscaler.write_token, 0);

    // In an ordinary namespace every role gets both tokens, as from `CreateOrOpenObject`.
    let tenant_fut = api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Future,
            "tenant-a",
            "app-fut",
        ))
        .expect("api creates a future in tenant-a");
    let by_worker = worker
        .open_object("tenant-a", "app-fut", None)
        .expect("worker opens the tenant future");
    assert_eq!(by_worker.read_token, tenant_fut.read_token);
    assert_eq!(by_worker.write_token, tenant_fut.write_token);

    drop(worker);
    drop(api);
    handle.shutdown();
}

#[test]
fn sync_opcodes_restricted_to_data_node_and_unauthenticated() {
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-sync"),
    );
    let svc = Arc::new(DataService::in_memory());
    let handle = DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&svc), srv_cfg)
        .expect("bind_tcp_tls")
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .spawn();
    let addr = tcp_addr(handle.bound_addr());

    let connect = |role: &SvidRole| {
        DataClient::connect_tcp_tls_default_name(addr, make_client_cfg(&authority, role))
            .expect("connect mtls")
    };

    let sample_dict_delta = [DictDeltaEntry {
        key: b"k".to_vec(),
        deleted: false,
        hlc_ms: 1_000,
        logical: 1,
        region_id: 2,
        value: b"v".to_vec(),
    }];
    let sample_counter_delta = [CounterDeltaSlot {
        region_id: 2,
        pos: 7,
        neg: 0,
    }];

    // Every non-DataNode SPIFFE role (including api, autoscaler, worker, switch, edge, scheduler,
    // non-data log, and membership) must be refused on both reserved and ordinary namespaces
    // without creating any object.
    let all_roles: &[(&str, SvidRole)] = &[
        ("api", SvidRole::api(REGION_US, "api-sync")),
        ("autoscaler", SvidRole::autoscaler(REGION_US, "as-sync")),
        ("worker", SvidRole::worker(REGION_US, "w-sync")),
        ("switch", SvidRole::switch(REGION_US, "sw-sync")),
        ("edge", SvidRole::edge(REGION_US, "edge-sync")),
        ("scheduler", SvidRole::scheduler(REGION_US, "sched-sync")),
        ("log", SvidRole::log(REGION_US, "0", "log-sync")),
        ("membership", SvidRole::membership(REGION_US, "mem-sync")),
    ];
    for (role_label, role) in all_roles {
        let mut cli = connect(role);
        for ns in ["rvisor.test", "tenant-a"] {
            let dict_name = format!("sync-dict-{role_label}");
            let err = cli
                .sync_dict_delta(ns, &dict_name, 2, &sample_dict_delta)
                .expect_err("non-DataNode sync_dict_delta must fail");
            assert_unauthorized_sync(&err, role_label, Opcode::SyncDictDelta, &dict_name);

            let counter_name = format!("sync-counter-{role_label}");
            let err = cli
                .sync_counter_delta(ns, &counter_name, 2, &sample_counter_delta)
                .expect_err("non-DataNode sync_counter_delta must fail");
            assert_unauthorized_sync(&err, role_label, Opcode::SyncCounterDelta, &counter_name);
        }
    }

    // Verify zero objects were created by any refused call.
    let mut api = connect(&SvidRole::api(REGION_US, "api-check"));
    assert!(
        api.list_objects("", None)
            .expect("api list_objects")
            .is_empty(),
        "refused sync calls must not create any objects"
    );

    // Peer DataNode succeeds on both reserved and ordinary namespaces.
    let mut peer = connect(&SvidRole::log(REGION_EU, DEFAULT_DATA_SVID_SHARD, "peer-1"));
    for ns in ["rvisor.test", "tenant-a"] {
        assert_eq!(
            peer.sync_dict_delta(ns, "peer-dict", 2, &sample_dict_delta)
                .expect("DataNode sync_dict_delta"),
            1
        );
        assert_eq!(
            peer.sync_counter_delta(ns, "peer-counter", 2, &sample_counter_delta)
                .expect("DataNode sync_counter_delta"),
            7
        );
    }
    assert_eq!(api.list_objects("", None).unwrap().len(), 4);

    drop(peer);
    drop(api);
    handle.shutdown();

    // Caller::Job (worker presenting a valid job grant) is refused on both namespaces without
    // creating any object.
    let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(11).unwrap());
    let audience = format!("{TRUST_DOMAIN}/{DEFAULT_DATA_SVID_SHARD}");
    let grant_svc = Arc::new(DataService::in_memory());
    assert!(grant_svc.require_grants(
        DataGrantVerifier::new([issuer.active_public_key()]),
        audience.clone(),
    ));
    let grant_srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-grant-sync"),
    );
    let grant_handle =
        DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&grant_svc), grant_srv_cfg)
            .expect("bind_tcp_tls grant")
            .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
            .spawn();
    let grant_addr = tcp_addr(grant_handle.bound_addr());

    let worker_role = SvidRole::worker(REGION_US, "w-grant");
    let worker_uri = SvidId::from_role(TRUST_DOMAIN, &worker_role)
        .unwrap()
        .to_spiffe_uri();
    let not_after_unix_ms = (now_unix_secs() as u64).saturating_mul(1000) + 3_600_000;
    let grant = DataGrant {
        kid: 11,
        job_id: JobId::new(0, 77),
        incarnation: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        worker_id: 1,
        not_after_unix_ms,
        ephemeral_kinds: 0,
        audience,
        namespace: "tenant-a".into(),
        holder: worker_uri,
        entries: Vec::new(),
    };
    let mut job_client = DataClient::connect_tcp_tls_default_name(
        grant_addr,
        make_client_cfg(&authority, &worker_role),
    )
    .expect("connect grant worker");
    let grant_slot = job_client
        .present_grant(&issuer.issue(&grant).unwrap())
        .expect("present grant");
    job_client.act_under_grant(Some(grant_slot));

    for ns in ["rvisor.test", "tenant-a"] {
        let err = job_client
            .sync_dict_delta(ns, "job-dict", 2, &sample_dict_delta)
            .expect_err("Caller::Job sync_dict_delta must fail");
        assert_eq!(err.status_code(), StatusCode::Unauthorized);

        let err = job_client
            .sync_counter_delta(ns, "job-counter", 2, &sample_counter_delta)
            .expect_err("Caller::Job sync_counter_delta must fail");
        assert_eq!(err.status_code(), StatusCode::Unauthorized);
    }

    let mut grant_api = DataClient::connect_tcp_tls_default_name(
        grant_addr,
        make_client_cfg(&authority, &SvidRole::api(REGION_US, "api-grant-check")),
    )
    .expect("connect grant api");
    assert!(
        grant_api
            .list_objects("", None)
            .expect("grant_api list_objects")
            .is_empty(),
        "refused Caller::Job sync calls must not create any objects"
    );
    drop(job_client);
    drop(grant_api);
    grant_handle.shutdown();

    // Unauthenticated listener (Caller::None) still allows both sync opcodes on both namespaces.
    let plain_handle = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::new(DataService::in_memory()),
    )
    .expect("bind plain tcp")
    .spawn();
    let mut plain = DataClient::connect(plain_handle.bound_addr()).expect("connect plain tcp");
    for ns in ["rvisor.test", "tenant-a"] {
        assert_eq!(
            plain
                .sync_dict_delta(ns, "plain-dict", 2, &sample_dict_delta)
                .expect("Caller::None sync_dict_delta"),
            1
        );
        assert_eq!(
            plain
                .sync_counter_delta(ns, "plain-counter", 2, &sample_counter_delta)
                .expect("Caller::None sync_counter_delta"),
            7
        );
    }
    drop(plain);
    plain_handle.shutdown();
}

#[test]
fn session_lifecycle_opcodes_are_gated_by_caller_role() {
    let authority = new_authority();
    let srv_cfg = make_server_cfg(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-session-auth"),
    );
    let svc = Arc::new(DataService::in_memory());
    let handle = DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&svc), srv_cfg)
        .expect("bind_tcp_tls")
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .spawn();
    let addr = tcp_addr(handle.bound_addr());

    let connect = |role: &SvidRole| {
        DataClient::connect_tcp_tls_default_name(addr, make_client_cfg(&authority, role))
            .expect("connect mtls")
    };

    // Establish an active `api` session with an ephemeral object that unauthorized roles must
    // neither extend nor revoke.
    let mut api = connect(&SvidRole::api(REGION_US, "api-sess"));
    let (api_sid, _) = api
        .open_session(60_000, "api-owner")
        .expect("api open_session");
    let eph = api
        .create_or_open(&CreateOrOpenReq::ephemeral(
            ObjectKind::Counter,
            "tenant-a",
            api_sid,
        ))
        .expect("create ephemeral counter");
    assert_eq!(api.counter_add(eph.object_id, 42, false).unwrap(), 42);

    // Rejected roles: Autoscaler, Edge, Switch, Membership, and non-data Log (shard "0").
    let rejected_roles: &[(&str, SvidRole)] = &[
        ("autoscaler", SvidRole::autoscaler(REGION_US, "as-sess")),
        ("edge", SvidRole::edge(REGION_US, "edge-sess")),
        ("switch", SvidRole::switch(REGION_US, "sw-sess")),
        ("membership", SvidRole::membership(REGION_US, "mem-sess")),
        ("log", SvidRole::log(REGION_US, "0", "log-sess")),
    ];
    for (role_label, role) in rejected_roles {
        let mut cli = connect(role);

        let err = cli
            .open_session(30_000, "unauth")
            .expect_err("rejected role open_session must fail");
        assert_eq!(
            err.status_code(),
            StatusCode::Unauthorized,
            "{role_label} open_session: {err:?}"
        );
        assert!(
            err.to_string().contains(role_label),
            "{role_label} open_session error must name role: {err}"
        );

        let err = cli
            .session_open_fenced(30_000, JobId::new(0, 99), 1, 1)
            .expect_err("rejected role session_open_fenced must fail");
        assert_eq!(
            err.status_code(),
            StatusCode::Unauthorized,
            "{role_label} session_open_fenced: {err:?}"
        );
        assert!(
            err.to_string().contains(role_label),
            "{role_label} session_open_fenced error must name role: {err}"
        );

        let err = cli
            .heartbeat_session(api_sid, 120_000)
            .expect_err("rejected role heartbeat_session must fail");
        assert_eq!(
            err.status_code(),
            StatusCode::Unauthorized,
            "{role_label} heartbeat_session: {err:?}"
        );
        assert!(
            err.to_string().contains(role_label),
            "{role_label} heartbeat_session error must name role: {err}"
        );

        let err = cli
            .close_session(api_sid)
            .expect_err("rejected role close_session must fail");
        assert_eq!(
            err.status_code(),
            StatusCode::Unauthorized,
            "{role_label} close_session: {err:?}"
        );
        assert!(
            err.to_string().contains(role_label),
            "{role_label} close_session error must name role: {err}"
        );
    }

    // The `api` session and its ephemeral object must remain completely intact.
    api.heartbeat_session(api_sid, 60_000)
        .expect("api session still alive");
    assert_eq!(
        api.counter_get(eph.object_id, false)
            .expect("ephemeral counter still exists"),
        42
    );

    // Allowed roles: Scheduler, Api, Worker, and peer DataNode (log on DEFAULT_DATA_SVID_SHARD).
    let allowed_roles: &[(&str, SvidRole, u64)] = &[
        (
            "scheduler",
            SvidRole::scheduler(REGION_US, "sched-sess"),
            101,
        ),
        ("api", SvidRole::api(REGION_US, "api-sess-2"), 102),
        ("worker", SvidRole::worker(REGION_US, "w-sess"), 103),
        (
            "data-node",
            SvidRole::log(REGION_EU, DEFAULT_DATA_SVID_SHARD, "peer-sess"),
            104,
        ),
    ];
    for (label, role, job_seq) in allowed_roles {
        let mut cli = connect(role);
        let (sid, _) = cli
            .open_session(30_000, label)
            .unwrap_or_else(|e| panic!("{label} open_session failed: {e:?}"));
        cli.heartbeat_session(sid, 30_000)
            .unwrap_or_else(|e| panic!("{label} heartbeat_session failed: {e:?}"));
        assert_eq!(
            cli.close_session(sid)
                .unwrap_or_else(|e| panic!("{label} close_session failed: {e:?}")),
            0
        );

        let (fsid, _) = cli
            .session_open_fenced(30_000, JobId::new(0, *job_seq), 1, 1)
            .unwrap_or_else(|e| panic!("{label} session_open_fenced failed: {e:?}"));
        cli.heartbeat_session(fsid, 30_000)
            .unwrap_or_else(|e| panic!("{label} fenced heartbeat_session failed: {e:?}"));
        assert_eq!(
            cli.close_session(fsid)
                .unwrap_or_else(|e| panic!("{label} fenced close_session failed: {e:?}")),
            0
        );
    }

    assert_eq!(api.close_session(api_sid).expect("api close_session"), 1);
    drop(api);
    handle.shutdown();
}
