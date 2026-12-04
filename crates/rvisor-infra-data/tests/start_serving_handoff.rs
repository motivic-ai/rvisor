#![forbid(unsafe_code)]

//! Issue #2416: enforce the `DataService::start_serving` handoff on direct frame dispatch
//! and on `DataRpcHandler::new`, while keeping replay-only inspection working without writes.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::rpc::{from_rpc_error, method_id};
use rvisor_infra_data::{
    BinReader, BinWriter, Caller, CreateOrOpenReq, DataClient, DataError, DataLog, DataLogEntry,
    DataRpcHandler, DataServer, DataService, DataServiceConfig, DurabilityMode, ListenEndpoint,
    LocalWalDataLog, ObjectKind, Opcode, SystemClock,
};
use rvisor_protocol::LeaderTerm;
use rvisor_rpc::{CallOptions, ClientConnectConfig, RvrpServer, RvrpServerConfig, SyncClientConn};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = env::temp_dir().join(format!(
            "rvisor-data-start-serving-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).expect("create temp dir");
        Self(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Seed a local WAL with one ordinary session owning a durable counter set to `7`,
/// then drop the server without closing the session (simulating a crash/restart).
fn seed_wal_with_ordinary_session_counter(dir: &Path) -> u64 {
    let log = Arc::new(
        LocalWalDataLog::open(dir, DurabilityMode::WalFdatasyncGroupCommit)
            .expect("open seed local wal"),
    );
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            log,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open seed service"),
    );
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind seed server")
        .with_reaper(false)
        .spawn();
    let mut client = DataClient::connect(srv.bound_addr()).expect("connect seed client");
    let (sid, _exp) = client
        .open_session(60_000, "ordinary")
        .expect("open session");
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "handoff", sid);
    req.durable_default = true;
    let oid = client
        .create_or_open(&req)
        .expect("create counter")
        .object_id;
    let val = client.counter_add(oid, 7, true).expect("counter add 7");
    assert_eq!(val, 7);
    drop(client);
    srv.shutdown();
    oid
}

fn counter_get_payload(oid: u64) -> Vec<u8> {
    let mut w = BinWriter::with_capacity(8);
    w.write_u64(oid);
    w.into_vec()
}

fn reopen_local(dir: &Path) -> (Arc<LocalWalDataLog>, DataService) {
    let log = Arc::new(
        LocalWalDataLog::open(dir, DurabilityMode::WalFdatasyncGroupCommit)
            .expect("reopen local wal"),
    );
    let svc = DataService::open(
        DataServiceConfig::default(),
        Arc::clone(&log) as Arc<dyn DataLog>,
        Arc::new(MemoryStore::new()),
        Arc::new(SystemClock::new()),
    )
    .expect("reopen service");
    (log, svc)
}

#[test]
fn replay_only_inspection_works_without_start_serving_and_writes_nothing_to_wal() {
    let dir = TempDir::new("replay-only");
    let oid = seed_wal_with_ordinary_session_counter(dir.path());

    let (log, svc) = reopen_local(dir.path());
    let index_before = log.last_index();
    assert!(index_before > 0, "seeded WAL must be non-empty");

    // Replay-only inspection works without calling `start_serving` and does not mutate the WAL.
    let snap = svc
        .encode_snapshot(index_before, LeaderTerm(0))
        .expect("encode_snapshot works on replay-only service");
    assert!(!snap.is_empty());
    assert_eq!(
        log.last_index(),
        index_before,
        "replay-only inspection must not append to the WAL"
    );

    // Restoring that snapshot into an in-memory inspector confirms the counter (value 7) was
    // replayed into the catalog before any serving handoff.
    let inspector = DataService::in_memory();
    inspector.restore_snapshot(&snap).expect("restore snapshot");
    let mut out = BinWriter::new();
    let (res, _) =
        inspector.dispatch_frame(Opcode::CounterGet, 0, 1, counter_get_payload(oid), &mut out);
    res.expect("read counter from inspected snapshot");
    let mut r = BinReader::new(out.as_slice());
    assert_eq!(r.read_i64().expect("decode counter value"), 7);
    assert_eq!(log.last_index(), index_before);
}

#[test]
fn direct_dispatch_refused_before_start_serving_and_sweeps_after() {
    let dir = TempDir::new("direct-dispatch");
    let oid = seed_wal_with_ordinary_session_counter(dir.path());
    let (_log, svc) = reopen_local(dir.path());

    let mut out = BinWriter::new();
    let (r1, _) = svc.dispatch_frame(Opcode::CounterGet, 0, 1, counter_get_payload(oid), &mut out);
    assert!(
        matches!(r1, Err(DataError::InternalError(_))),
        "dispatch_frame before start_serving must be refused, got: {r1:?}"
    );
    assert!(out.as_slice().is_empty());

    let (r2, _) = svc.dispatch_frame_for_conn(
        42,
        Opcode::CounterGet,
        0,
        2,
        counter_get_payload(oid),
        &mut out,
    );
    assert!(
        matches!(r2, Err(DataError::InternalError(_))),
        "dispatch_frame_for_conn before start_serving must be refused, got: {r2:?}"
    );

    let (r3, _) = svc.dispatch_frame_for_caller(
        42,
        Caller::None,
        Opcode::CounterGet,
        0,
        3,
        counter_get_payload(oid),
        &mut out,
    );
    assert!(
        matches!(r3, Err(DataError::InternalError(_))),
        "dispatch_frame_for_caller before start_serving must be refused, got: {r3:?}"
    );

    // Handoff sweeps the ownerless counter; second call is an idempotent no-op.
    svc.start_serving().expect("start_serving succeeds");
    svc.start_serving().expect("start_serving is idempotent");

    let (r4, _) = svc.dispatch_frame(Opcode::CounterGet, 0, 4, counter_get_payload(oid), &mut out);
    assert!(
        matches!(r4, Err(DataError::NotFound(_))),
        "ownerless counter must be deleted after start_serving, got: {r4:?}"
    );

    // Normal requests now succeed.
    let mut create_w = BinWriter::new();
    CreateOrOpenReq::named(ObjectKind::Counter, "handoff", "fresh").encode(&mut create_w);
    let (r5, _) = svc.dispatch_frame(
        Opcode::CreateOrOpenObject,
        0,
        5,
        create_w.into_vec(),
        &mut out,
    );
    r5.expect("normal create_or_open succeeds after start_serving");
}

#[test]
fn data_rpc_handler_new_runs_start_serving_and_sweeps_for_raw_rvrp_server() {
    let dir = TempDir::new("raw-rvrp");
    let oid = seed_wal_with_ordinary_session_counter(dir.path());
    let (_log, svc) = reopen_local(dir.path());

    // Handing the reopened service directly to DataRpcHandler::new runs start_serving() and
    // sweeps the ownerless counter before the caller starts its own RvrpServer.
    let handler = DataRpcHandler::new(Arc::new(svc)).expect("DataRpcHandler::new sweeps cleanly");
    let mut srv = RvrpServer::start(RvrpServerConfig::default(), Arc::new(handler))
        .expect("start raw RvrpServer");

    let cfg = ClientConnectConfig {
        max_message_bytes: 16 * 1024 * 1024,
        ..ClientConnectConfig::default()
    };
    let mut conn = SyncClientConn::connect(srv.addr(), cfg).expect("connect raw RvrpServer");
    let res = conn.call_unary_slice(
        method_id(Opcode::CounterGet),
        &counter_get_payload(oid),
        &CallOptions::default(),
    );
    let rpc_err = res.expect_err("ownerless counter must not be readable over raw RvrpServer");
    let data_err = from_rpc_error(rpc_err);
    assert!(
        matches!(data_err, DataError::NotFound(_)),
        "expected NotFound for swept ownerless counter, got: {data_err:?}"
    );

    // Fresh object creation over the same raw RvrpServer succeeds.
    let mut create_w = BinWriter::new();
    CreateOrOpenReq::named(ObjectKind::Counter, "handoff", "after-rpc").encode(&mut create_w);
    conn.call_unary_slice(
        method_id(Opcode::CreateOrOpenObject),
        create_w.as_slice(),
        &CallOptions::default(),
    )
    .expect("fresh object creation succeeds on raw RvrpServer");

    drop(conn);
    srv.shutdown();
}

/// Wrapper over a local `LocalWalDataLog` that can inject append failures during `start_serving`.
struct FailingAppendLog {
    inner: Arc<LocalWalDataLog>,
    fail_appends: AtomicBool,
}

impl DataLog for FailingAppendLog {
    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        if self.fail_appends.load(Ordering::Acquire) {
            return Err(DataError::Io("injected sweep append failure".into()));
        }
        self.inner.append(payload)
    }

    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        if self.fail_appends.load(Ordering::Acquire) {
            return Err(DataError::Io("injected sweep append failure".into()));
        }
        self.inner.append_batch(payloads)
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<DataLogEntry>, DataError> {
        self.inner.replay_from(from_index)
    }

    fn leader_term(&self) -> LeaderTerm {
        self.inner.leader_term()
    }

    fn advance_leader_term(&self, term: LeaderTerm) -> Result<LeaderTerm, DataError> {
        self.inner.advance_leader_term(term)
    }

    fn last_index(&self) -> u64 {
        self.inner.last_index()
    }

    fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
        self.inner.compact_up_to(up_to_index)
    }

    fn flush(&self) -> Result<(), DataError> {
        self.inner.flush()
    }
}

#[test]
fn failed_start_serving_returns_err_from_handler_and_keeps_dispatch_refused() {
    let dir = TempDir::new("fallible-handoff");
    let oid = seed_wal_with_ordinary_session_counter(dir.path());

    let inner = Arc::new(
        LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit)
            .expect("reopen local wal"),
    );
    let log = Arc::new(FailingAppendLog {
        inner,
        fail_appends: AtomicBool::new(true),
    });
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::clone(&log) as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open service over failing log"),
    );

    // 1. Constructing DataRpcHandler fails when the sweep's DELETE cannot be persisted.
    let handler_res = DataRpcHandler::new(Arc::clone(&svc));
    assert!(
        matches!(handler_res, Err(DataError::Io(_))),
        "DataRpcHandler::new must propagate start_serving failure"
    );

    // 2. Direct dispatch MUST still refuse (never serve the unswept counter value 7).
    let mut out = BinWriter::new();
    let (res, _) = svc.dispatch_frame(Opcode::CounterGet, 0, 1, counter_get_payload(oid), &mut out);
    assert!(
        matches!(res, Err(DataError::InternalError(_))),
        "dispatch_frame must still refuse after failed start_serving, got: {res:?}"
    );
    assert!(out.as_slice().is_empty());

    // 3. Once the log recovers, retrying DataRpcHandler::new completes the sweep and serves NotFound.
    log.fail_appends.store(false, Ordering::Release);
    let _handler = DataRpcHandler::new(Arc::clone(&svc))
        .expect("DataRpcHandler::new succeeds once log accepts the sweep DELETE");
    let (after, _) =
        svc.dispatch_frame(Opcode::CounterGet, 0, 2, counter_get_payload(oid), &mut out);
    assert!(
        matches!(after, Err(DataError::NotFound(_))),
        "ownerless counter must be NotFound after retry succeeds, got: {after:?}"
    );
}
