#![forbid(unsafe_code)]

//! `DataService` behind `RvrpServer`: inline and parked calls, structured errors, pipelined
//! durable bursts, and long-poll wakeups, driven with `rvisor_rpc::SyncClientConn`.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::rpc::{from_rpc_error, method_id};
use rvisor_infra_data::{
    BinReader, BinWriter, BoundAddress, CreateOrOpenReq, CreateOrOpenResp, DataError, DataLog,
    DataLogEntry, DataRpcHandler, DataRpcServer, DataService, DataServiceConfig, DurabilityMode,
    ListenEndpoint, LocalWalDataLog, ObjectKind, Opcode, SystemClock,
};
use rvisor_protocol::LeaderTerm;
use rvisor_rpc::{
    CallOptions, ClientConn, ClientConnectConfig, RpcError, SyncClientConn, UnaryCall,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = env::temp_dir().join(format!(
            "rvisor-data-rvrp-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).expect("create temp dir");
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn start(service: DataService) -> DataRpcServer {
    DataRpcServer::start(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        DataRpcHandler::new(Arc::new(service)),
        64,
    )
    .expect("start rvrp data server")
}

fn connect(server: &DataRpcServer) -> SyncClientConn {
    let BoundAddress::Tcp(addr) = server.bound_addr() else {
        unreachable!()
    };
    let cfg = ClientConnectConfig {
        max_message_bytes: 16 * 1024 * 1024,
        ..ClientConnectConfig::default()
    };
    SyncClientConn::connect(*addr, cfg).expect("connect")
}

fn call(
    c: &mut SyncClientConn,
    op: Opcode,
    body: &[u8],
    durable: bool,
) -> Result<Vec<u8>, DataError> {
    let opts = CallOptions::default().with_durable(durable);
    c.call_unary_slice(method_id(op), body, &opts)
        .map(<[u8]>::to_vec)
        .map_err(from_rpc_error)
}

fn create(c: &mut SyncClientConn, kind: ObjectKind, name: &str) -> u64 {
    let mut w = BinWriter::new();
    CreateOrOpenReq::named(kind, "t", name).encode(&mut w);
    let resp = call(c, Opcode::CreateOrOpenObject, w.as_slice(), false).expect("create");
    CreateOrOpenResp::decode(&mut BinReader::new(&resp))
        .expect("decode create")
        .object_id
}

fn ring_tail(c: &mut SyncClientConn, ring: u64) -> u64 {
    let mut stats = BinWriter::new();
    stats.write_u64(ring);
    let resp = call(c, Opcode::RingStats, stats.as_slice(), false).expect("stats");
    let mut r = BinReader::new(&resp);
    let _earliest = r.read_u64().unwrap();
    r.read_u64().unwrap()
}

fn counter_add_body(id: u64, delta: i64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(id);
    w.write_i64(delta);
    w.into_vec()
}

fn wal_service(dir: &TempDir) -> DataService {
    let log = LocalWalDataLog::open(&dir.0, DurabilityMode::WalFdatasyncGroupCommit).expect("wal");
    DataService::open(
        DataServiceConfig::default(),
        Arc::new(log),
        Arc::new(MemoryStore::new()),
        Arc::new(SystemClock::new()),
    )
    .expect("open service")
}

#[test]
fn inline_dict_roundtrip_and_structured_errors() {
    let server = start(DataService::in_memory());
    let mut c = connect(&server);
    let dict = create(&mut c, ObjectKind::Dict, "d");

    let mut put = BinWriter::new();
    put.write_u64(dict);
    put.write_u32(1);
    put.write_bytes(b"k");
    put.write_bytes(b"v1");
    call(&mut c, Opcode::DictPut, put.as_slice(), false).expect("put");

    let mut get = BinWriter::new();
    get.write_u64(dict);
    get.write_u32(1);
    get.write_bytes(b"k");
    let resp = call(&mut c, Opcode::DictGet, get.as_slice(), false).expect("get");
    let mut r = BinReader::new(&resp);
    assert_eq!(r.read_u32().unwrap(), 1);
    assert!(r.read_bool_u8("present").unwrap());
    let _ver = r.read_u64().unwrap();
    assert_eq!(r.read_bytes_slice().unwrap(), b"v1");

    let err = call(
        &mut c,
        Opcode::DictGet,
        &counter_add_body(9_999, 0)[..8],
        false,
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            DataError::InvalidFrame(_) | DataError::InvalidArgument(_)
        ),
        "{err:?}"
    );

    let mut missing = BinWriter::new();
    missing.write_u64(9_999);
    missing.write_u32(0);
    let err = call(&mut c, Opcode::DictGet, missing.as_slice(), false).unwrap_err();
    assert!(matches!(err, DataError::NotFound(_)), "{err:?}");

    let counter = create(&mut c, ObjectKind::Counter, "c");
    let mut kind = BinWriter::new();
    kind.write_u64(counter);
    kind.write_u32(0);
    let err = call(&mut c, Opcode::DictGet, kind.as_slice(), false).unwrap_err();
    assert!(matches!(err, DataError::KindMismatch(_)), "{err:?}");
}

#[test]
fn pipelined_durable_counter_burst_replies_in_order_and_survives_restart() {
    let dir = TempDir::new("burst");
    let id;
    {
        let server = start(wal_service(&dir));
        let mut c = connect(&server);
        id = create(&mut c, ObjectKind::Counter, "c");
        let body = counter_add_body(id, 1);
        let opts = CallOptions::default().with_durable(true);
        for wave in 0..4i64 {
            let calls: Vec<UnaryCall<'_>> = (0..16)
                .map(|_| UnaryCall::new(method_id(Opcode::CounterAdd), &body, &opts))
                .collect();
            let replies = c.call_unary_batch(&calls).expect("batch");
            let values: Vec<i64> = replies
                .into_iter()
                .map(|r| i64::from_le_bytes(r.expect("add")[..8].try_into().unwrap()))
                .collect();
            let expect: Vec<i64> = (1..=16).map(|i| wave * 16 + i).collect();
            assert_eq!(values, expect);
        }
    }
    let server = start(wal_service(&dir));
    let mut c = connect(&server);
    let mut get = BinWriter::new();
    get.write_u64(id);
    let resp = call(&mut c, Opcode::CounterGet, get.as_slice(), false).expect("get");
    assert_eq!(i64::from_le_bytes(resp[..8].try_into().unwrap()), 64);
}

#[test]
fn ring_fetch_long_poll_parks_and_wakes_on_append() {
    let server = start(DataService::in_memory());
    let mut c = connect(&server);
    let ring = create(&mut c, ObjectKind::Ring, "r");
    let tail = ring_tail(&mut c, ring);
    let mut stats = BinWriter::new();
    stats.write_u64(ring);

    let mut consumer = connect(&server);
    let waiter = thread::spawn(move || {
        let mut req = BinWriter::new();
        req.write_u64(ring);
        req.write_str("");
        req.write_u64(tail);
        req.write_u32(1);
        req.write_u32(0);
        req.write_u32(10_000);
        let t = Instant::now();
        let resp = call(&mut consumer, Opcode::RingFetch, req.as_slice(), false).expect("fetch");
        let mut r = BinReader::new(&resp);
        let _next = r.read_u64().unwrap();
        let _tail = r.read_u64().unwrap();
        (r.read_u32().unwrap(), t.elapsed())
    });

    thread::sleep(Duration::from_millis(100));
    // The parked fetch must not block other calls, on this connection or another.
    call(&mut c, Opcode::RingStats, stats.as_slice(), false).expect("stats while parked");
    let mut append = BinWriter::new();
    append.write_u64(ring);
    append.write_u32(1);
    append.write_bytes(b"hello");
    call(&mut c, Opcode::RingAppend, append.as_slice(), false).expect("append");
    let (count, waited) = waiter.join().expect("waiter");
    assert_eq!(count, 1);
    assert!(waited < Duration::from_secs(5), "fetch waited {waited:?}");
}

#[test]
fn calls_behind_a_parked_call_keep_connection_order() {
    let server = start(DataService::in_memory());
    let mut c = connect(&server);
    let ring = create(&mut c, ObjectKind::Ring, "o");
    let tail = ring_tail(&mut c, ring);
    let mut fetch = BinWriter::new();
    fetch.write_u64(ring);
    fetch.write_str("");
    fetch.write_u64(tail);
    fetch.write_u32(1);
    fetch.write_u32(0);
    fetch.write_u32(200);
    let mut append = BinWriter::new();
    append.write_u64(ring);
    append.write_u32(1);
    append.write_bytes(b"x");
    let opts = CallOptions::default();
    // The fetch parks for up to 200 ms; the append queued behind it must run after it,
    // so the fetch sees an empty ring.
    let calls = [
        UnaryCall::new(method_id(Opcode::RingFetch), fetch.as_slice(), &opts),
        UnaryCall::new(method_id(Opcode::RingAppend), append.as_slice(), &opts),
    ];
    let replies = c.call_unary_batch(&calls).expect("batch");
    let fetched = replies[0].as_ref().map_err(|e| from_rpc_error(e.clone()));
    let mut r = BinReader::new(fetched.as_ref().expect("fetch"));
    let _next = r.read_u64().unwrap();
    let _tail = r.read_u64().unwrap();
    assert_eq!(r.read_u32().unwrap(), 0);
    assert!(replies[1].is_ok());
}

#[test]
fn unary_call_split_across_frames_is_rejected() {
    let server = start(DataService::in_memory());
    let BoundAddress::Tcp(addr) = server.bound_addr() else {
        unreachable!()
    };
    let conn = ClientConn::connect(*addr, ClientConnectConfig::default()).expect("connect");
    let mut stream = conn
        .open_stream(method_id(Opcode::Ping), &CallOptions::default())
        .expect("open");
    stream.send(&7u64.to_le_bytes()).expect("send");
    stream.close_send().expect("half-close");
    let err = stream.recv_next().expect_err("must be rejected");
    assert_eq!(err.code, rvisor_rpc::StatusCode::InvalidArgument, "{err:?}");
}

/// Local WAL whose syncs fail while `fail` is set: appends still reach the WAL, but no call
/// may be acknowledged or applied.
struct FailSyncLog {
    inner: LocalWalDataLog,
    fail: AtomicBool,
}

impl FailSyncLog {
    fn check(&self) -> Result<(), DataError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(DataError::Io("injected fdatasync failure".into()));
        }
        Ok(())
    }
}

impl DataLog for FailSyncLog {
    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        self.check()?;
        self.inner.append(payload)
    }
    fn append_enqueue(&self, payload: &[u8]) -> Result<(u64, u64), DataError> {
        self.inner.append_enqueue(payload)
    }
    fn append_enqueue_prefixed(
        &self,
        prefix: &[u8],
        payload: &[u8],
    ) -> Result<(u64, u64), DataError> {
        self.inner.append_enqueue_prefixed(prefix, payload)
    }
    fn append_batch_enqueue(&self, payloads: &[Vec<u8>]) -> Result<(Vec<u64>, u64), DataError> {
        self.inner.append_batch_enqueue(payloads)
    }
    fn wait_synced(&self, tok: u64) -> Result<(), DataError> {
        self.check()?;
        self.inner.wait_synced(tok)
    }
    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        self.check()?;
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

fn service_on(log: Arc<dyn DataLog>) -> DataService {
    DataService::open(
        DataServiceConfig::default(),
        log,
        Arc::new(MemoryStore::new()),
        Arc::new(SystemClock::new()),
    )
    .expect("open service")
}

fn dict_put_body(id: u64, key: &str, val: &[u8]) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(id);
    w.write_u32(1);
    w.write_bytes(key.as_bytes());
    w.write_bytes(val);
    w.into_vec()
}

fn dict_get_body(id: u64, key: &str) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(id);
    w.write_u32(1);
    w.write_bytes(key.as_bytes());
    w.into_vec()
}

fn dict_present(resp: &[u8]) -> bool {
    let mut r = BinReader::new(resp);
    assert_eq!(r.read_u32().unwrap(), 1);
    r.read_bool_u8("present").unwrap()
}

fn i64_of(reply: &Result<Vec<u8>, RpcError>) -> i64 {
    i64::from_le_bytes(reply.as_ref().expect("ok reply")[..8].try_into().unwrap())
}

#[test]
fn pipelined_durable_burst_shares_one_fdatasync() {
    let dir = TempDir::new("one-sync");
    let log =
        Arc::new(LocalWalDataLog::open(&dir.0, DurabilityMode::WalFdatasyncGroupCommit).unwrap());
    let server = start(service_on(Arc::clone(&log) as Arc<dyn DataLog>));
    let mut c = connect(&server);
    let cnt = create(&mut c, ObjectKind::Counter, "c");
    let dict = create(&mut c, ObjectKind::Dict, "d");
    let add = counter_add_body(cnt, 1);
    let puts: Vec<Vec<u8>> = (0..8)
        .map(|i| dict_put_body(dict, &format!("k{i}"), b"v"))
        .collect();
    let durable = CallOptions::default().with_durable(true);
    // The first burst also logs each object's creation; the later ones are the steady state.
    for round in 0..3i64 {
        let before = log.sync_count();
        let calls: Vec<UnaryCall<'_>> = (0..16)
            .map(|i| match i % 2 {
                0 => UnaryCall::new(method_id(Opcode::CounterAdd), &add, &durable),
                _ => UnaryCall::new(method_id(Opcode::DictPut), &puts[i / 2], &durable),
            })
            .collect();
        let replies = c.call_unary_batch(&calls).expect("batch");
        let adds: Vec<i64> = replies.iter().step_by(2).map(i64_of).collect();
        assert_eq!(adds, (1..=8).map(|i| round * 8 + i).collect::<Vec<_>>());
        assert!(replies.iter().all(Result::is_ok));
        if round > 0 {
            assert_eq!(log.sync_count() - before, 1, "burst {round}");
        }
    }
}

#[test]
fn failed_burst_sync_fails_every_call_and_applies_none() {
    let dir = TempDir::new("fail-sync");
    let log = Arc::new(FailSyncLog {
        inner: LocalWalDataLog::open(&dir.0, DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
        fail: AtomicBool::new(false),
    });
    let server = start(service_on(Arc::clone(&log) as Arc<dyn DataLog>));
    let mut c = connect(&server);
    let cnt = create(&mut c, ObjectKind::Counter, "c");
    let dict = create(&mut c, ObjectKind::Dict, "d");
    let add = counter_add_body(cnt, 10);
    let put5 = dict_put_body(dict, "k5", b"no");
    let put6 = dict_put_body(dict, "k6", b"no");
    let mut get = BinWriter::new();
    get.write_u64(cnt);
    let durable = CallOptions::default().with_durable(true);
    let plain = CallOptions::default();

    log.fail.store(true, Ordering::SeqCst);
    let mut calls: Vec<UnaryCall<'_>> = (0..4)
        .map(|_| UnaryCall::new(method_id(Opcode::CounterAdd), &add, &durable))
        .collect();
    calls.push(UnaryCall::new(method_id(Opcode::DictPut), &put5, &durable));
    calls.push(UnaryCall::new(method_id(Opcode::DictPut), &put6, &durable));
    calls.push(UnaryCall::new(
        method_id(Opcode::CounterGet),
        get.as_slice(),
        &plain,
    ));
    let replies = c.call_unary_batch(&calls).expect("batch");
    for (i, r) in replies[..6].iter().enumerate() {
        let err = r
            .as_ref()
            .expect_err("no durable call is acknowledged without its sync");
        let err = from_rpc_error(err.clone());
        assert!(err.to_string().contains("injected"), "call {i}: {err:?}");
    }
    assert_eq!(
        i64_of(&replies[6]),
        0,
        "the read after the burst sees nothing applied"
    );

    log.fail.store(false, Ordering::SeqCst);
    let resp = call(&mut c, Opcode::CounterGet, get.as_slice(), false).expect("get");
    assert_eq!(i64::from_le_bytes(resp[..8].try_into().unwrap()), 0);
    for key in ["k5", "k6"] {
        let resp = call(&mut c, Opcode::DictGet, &dict_get_body(dict, key), false).expect("get");
        assert!(!dict_present(&resp), "{key} applied after a failed sync");
    }
    let resp = call(&mut c, Opcode::CounterAdd, &counter_add_body(cnt, 7), true).expect("add");
    assert_eq!(i64::from_le_bytes(resp[..8].try_into().unwrap()), 7);
}

#[test]
fn calls_between_durable_writes_keep_connection_order() {
    let dir = TempDir::new("order");
    let server = start(wal_service(&dir));
    let mut c = connect(&server);
    let cnt = create(&mut c, ObjectKind::Counter, "c");
    let add = counter_add_body(cnt, 1);
    let mut get = BinWriter::new();
    get.write_u64(cnt);
    let durable = CallOptions::default().with_durable(true);
    let plain = CallOptions::default();
    let add_d = || UnaryCall::new(method_id(Opcode::CounterAdd), &add, &durable);
    let add_p = || UnaryCall::new(method_id(Opcode::CounterAdd), &add, &plain);
    let read = || UnaryCall::new(method_id(Opcode::CounterGet), get.as_slice(), &plain);
    let calls = [
        add_d(),
        read(),
        add_d(),
        add_d(),
        read(),
        add_p(),
        read(),
        add_d(),
    ];
    let replies = c.call_unary_batch(&calls).expect("batch");
    let values: Vec<i64> = replies.iter().map(i64_of).collect();
    assert_eq!(values, [1, 1, 2, 3, 3, 4, 4, 5]);
}

#[test]
fn durable_default_writes_without_the_wire_flag_complete() {
    let dir = TempDir::new("durable-default");
    let server = start(wal_service(&dir));
    let mut c = connect(&server);
    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "t", "dd");
    req.durable_default = true;
    let mut w = BinWriter::new();
    req.encode(&mut w);
    let resp = call(&mut c, Opcode::CreateOrOpenObject, w.as_slice(), false).expect("create");
    let cnt = CreateOrOpenResp::decode(&mut BinReader::new(&resp))
        .expect("decode create")
        .object_id;
    let add = counter_add_body(cnt, 1);
    let opts = CallOptions::default().with_deadline(Duration::from_secs(5));
    let calls: Vec<UnaryCall<'_>> = (0..8)
        .map(|_| UnaryCall::new(method_id(Opcode::CounterAdd), &add, &opts))
        .collect();
    let replies = c.call_unary_batch(&calls).expect("batch");
    let values: Vec<i64> = replies.iter().map(i64_of).collect();
    assert_eq!(values, (1..=8).collect::<Vec<_>>());
}
