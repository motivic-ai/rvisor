#![forbid(unsafe_code)]

//! `DataService` behind `RvrpServer`: inline and parked calls, structured errors, pipelined
//! durable bursts, and long-poll wakeups, driven with `rvisor_rpc::SyncClientConn`.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::rpc::{from_rpc_error, method_id, rpc_flags, to_rpc_error};
use rvisor_infra_data::{
    BinReader, BinWriter, BoundAddress, CreateOrOpenReq, CreateOrOpenResp, DataError, DataLog,
    DataLogEntry, DataRpcHandler, DataRpcServer, DataService, DataServiceConfig, DurabilityMode,
    FLAG_DURABLE, FLAG_STALE_OK, ListenEndpoint, LocalWalDataLog, ManualClock, ObjectKind, Opcode,
    SystemClock, UnresolvedSync,
};
use rvisor_protocol::LeaderTerm;
use rvisor_rpc::{
    CallOptions, ClientConn, ClientConnectConfig, FLAG_ACK, FLAG_END_STREAM, FLAG_HALF_CLOSE,
    FLAG_NO_META, FRAME_CANCEL, FRAME_DATA, FRAME_END_STREAM, FRAME_HELLO, FRAME_OPEN, FRAME_PING,
    FrameHeader as RpcHeader, HelloPayload, RpcError, StatusCode as RpcStatus, SyncClientConn,
    UnaryCall,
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
        DataRpcHandler::new(Arc::new(service)).expect("start serving for rvrp"),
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
fn outcome_unknown_survives_the_rvrp_mapping_and_not_applied_stays_definite() {
    let unknown = DataError::Timeout("WAL fdatasync failed, outcome unknown".into());
    let back = from_rpc_error(to_rpc_error(&unknown));
    assert_eq!(back, unknown);
    assert!(back.outcome_unknown());

    let refused = DataError::Io("WAL poisoned, not applied".into());
    let back = from_rpc_error(to_rpc_error(&refused));
    assert!(matches!(back, DataError::InternalError(_)), "{back:?}");
    assert!(!back.outcome_unknown());
}

#[test]
fn queue_stats_carries_the_oldest_queued_age_and_total_expired() {
    let clock = Arc::new(ManualClock::new(20_000));
    let service = DataService::open(
        DataServiceConfig::default(),
        Arc::new(LocalWalDataLog::in_memory()),
        Arc::new(MemoryStore::new()),
        clock.clone(),
    )
    .expect("open service");
    let server = start(service);
    let mut c = connect(&server);
    let queue = create(&mut c, ObjectKind::Queue, "q");
    let mut id = BinWriter::new();
    id.write_u64(queue);

    let resp = call(&mut c, Opcode::QueueStats, id.as_slice(), false).expect("stats");
    assert_eq!(resp.len(), 50);
    assert_eq!(resp[41], 0, "nothing queued: the age is absent");
    assert_eq!(u64::from_le_bytes(resp[42..50].try_into().unwrap()), 0);

    let mut put = BinWriter::new();
    put.write_u64(queue);
    put.write_u64(0); // max_wait_ms
    put.write_u32(1);
    put.write_bytes(b"job");
    call(&mut c, Opcode::QueuePut, put.as_slice(), false).expect("put");
    clock.advance_ms(1_500);

    let stats = call(&mut c, Opcode::QueueStats, id.as_slice(), false).expect("stats");
    let mut r = BinReader::new(&stats[41..]);
    assert_eq!(r.read_opt_u64().unwrap(), Some(1_500));
    assert_eq!(r.read_u64().unwrap(), 0);
    r.finish().unwrap();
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
        req.write_u32(30_000);
        // The call deadline outlasts the parked fetch, so a lost wakeup returns at 30 s.
        let opts = CallOptions::default().with_deadline(Duration::from_secs(60));
        let t = Instant::now();
        let resp = consumer
            .call_unary_slice(method_id(Opcode::RingFetch), req.as_slice(), &opts)
            .map(<[u8]>::to_vec)
            .map_err(from_rpc_error)
            .expect("fetch");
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
    assert!(waited < Duration::from_secs(10), "fetch waited {waited:?}");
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

/// Local WAL whose next sync fails once `fail_next_sync` is set, and which then stays
/// poisoned like `LocalWalDataLog`: every later append and sync fails.
struct FailSyncLog {
    inner: LocalWalDataLog,
    fail_next_sync: AtomicBool,
    poisoned: AtomicBool,
}

impl FailSyncLog {
    fn check(&self) -> Result<(), DataError> {
        if self.poisoned.load(Ordering::SeqCst) {
            return Err(DataError::Io("injected fdatasync failure".into()));
        }
        Ok(())
    }

    fn sync(&self) -> Result<(), DataError> {
        if self.fail_next_sync.swap(false, Ordering::SeqCst) {
            self.poisoned.store(true, Ordering::SeqCst);
        }
        self.check()
    }
}

impl DataLog for FailSyncLog {
    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        self.sync()?;
        self.inner.append(payload)
    }
    fn append_enqueue(&self, payload: &[u8]) -> Result<(u64, u64), DataError> {
        self.check()?;
        self.inner.append_enqueue(payload)
    }
    fn append_enqueue_prefixed(
        &self,
        prefix: &[u8],
        payload: &[u8],
    ) -> Result<(u64, u64), DataError> {
        self.check()?;
        self.inner.append_enqueue_prefixed(prefix, payload)
    }
    fn append_batch_enqueue(
        &self,
        payloads: &[Vec<u8>],
    ) -> Result<(Vec<u64>, u64), rvisor_infra_data::BatchEnqueueError> {
        self.check()?;
        self.inner.append_batch_enqueue(payloads)
    }
    fn wait_synced(&self, tok: u64) -> Result<(), DataError> {
        self.sync()?;
        self.inner.wait_synced(tok)
    }
    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        self.sync()?;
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
        fail_next_sync: AtomicBool::new(false),
        poisoned: AtomicBool::new(false),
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

    log.fail_next_sync.store(true, Ordering::SeqCst);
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

    let resp = call(&mut c, Opcode::CounterGet, get.as_slice(), false).expect("get");
    assert_eq!(i64::from_le_bytes(resp[..8].try_into().unwrap()), 0);
    for key in ["k5", "k6"] {
        let resp = call(&mut c, Opcode::DictGet, &dict_get_body(dict, key), false).expect("get");
        assert!(!dict_present(&resp), "{key} applied after a failed sync");
    }
    // The WAL stays poisoned: later durable writes fail too, and reads still see nothing.
    let err = call(&mut c, Opcode::CounterAdd, &counter_add_body(cnt, 7), true).unwrap_err();
    assert!(err.to_string().contains("injected"), "{err:?}");
    let resp = call(&mut c, Opcode::CounterGet, get.as_slice(), false).expect("get");
    assert_eq!(i64::from_le_bytes(resp[..8].try_into().unwrap()), 0);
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

fn wal_server(dir: &TempDir) -> (DataRpcServer, Arc<LocalWalDataLog>) {
    let log =
        Arc::new(LocalWalDataLog::open(&dir.0, DurabilityMode::WalFdatasyncGroupCommit).unwrap());
    (start(service_on(Arc::clone(&log) as Arc<dyn DataLog>)), log)
}

#[test]
fn burst_frame_cap_commits_mid_chunk_in_order() {
    let dir = TempDir::new("frame-cap");
    let (server, log) = wal_server(&dir);
    let mut c = connect(&server);
    let cnt = create(&mut c, ObjectKind::Counter, "c");
    call(&mut c, Opcode::CounterAdd, &counter_add_body(cnt, 0), true).expect("warm");
    let add = counter_add_body(cnt, 1);
    let mut get = BinWriter::new();
    get.write_u64(cnt);
    let durable = CallOptions::default().with_durable(true);
    let plain = CallOptions::default();
    let mut calls: Vec<UnaryCall<'_>> = (0..150)
        .map(|_| UnaryCall::new(method_id(Opcode::CounterAdd), &add, &durable))
        .collect();
    calls.push(UnaryCall::new(
        method_id(Opcode::CounterGet),
        get.as_slice(),
        &plain,
    ));
    let before = log.sync_count();
    let replies = c.call_unary_batch(&calls).expect("batch");
    let values: Vec<i64> = replies.iter().map(i64_of).collect();
    let mut expect: Vec<i64> = (1..=150).collect();
    expect.push(150);
    assert_eq!(values, expect);
    // 150 writes in bursts of at most 64 need at least three commits.
    assert!(
        log.sync_count() - before >= 3,
        "{}",
        log.sync_count() - before
    );
}

#[test]
fn durable_writes_spanning_read_chunks_all_commit() {
    let dir = TempDir::new("byte-cap");
    let (server, log) = wal_server(&dir);
    let mut c = connect(&server);
    let dict = create(&mut c, ObjectKind::Dict, "d");
    let val = vec![0x5a; 1024 * 1024];
    let puts: Vec<Vec<u8>> = (0..6)
        .map(|i| dict_put_body(dict, &format!("k{i}"), &val))
        .collect();
    let durable = CallOptions::default().with_durable(true);
    let calls: Vec<UnaryCall<'_>> = puts
        .iter()
        .map(|p| UnaryCall::new(method_id(Opcode::DictPut), p, &durable))
        .collect();
    let before = log.sync_count();
    let replies = c.call_unary_batch(&calls).expect("batch");
    assert!(replies.iter().all(Result::is_ok));
    // 6 MiB cannot arrive in one 4 MiB read chunk, so the hook commits at least twice.
    assert!(
        log.sync_count() - before >= 2,
        "{}",
        log.sync_count() - before
    );
    for i in 0..6 {
        let key = format!("k{i}");
        let resp = call(&mut c, Opcode::DictGet, &dict_get_body(dict, &key), false).expect("get");
        assert!(dict_present(&resp), "{key}");
    }
}

/// One `RVRP` connection written frame by frame, so a test can put `PING` and `CANCEL`
/// between pipelined calls in one write.
struct RawConn {
    stream: TcpStream,
    out: Vec<u8>,
}

impl RawConn {
    fn connect(server: &DataRpcServer) -> Self {
        let BoundAddress::Tcp(addr) = server.bound_addr() else {
            unreachable!()
        };
        let stream = TcpStream::connect(addr).expect("connect");
        stream.set_nodelay(true).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut c = Self {
            stream,
            out: Vec::new(),
        };
        let hello = HelloPayload {
            min_version: rvisor_rpc::MIN_PROTOCOL_VERSION,
            max_version: rvisor_rpc::CURRENT_PROTOCOL_VERSION,
            max_message_bytes: 16 * 1024 * 1024,
            initial_stream_window: rvisor_rpc::DEFAULT_STREAM_WINDOW,
            initial_conn_window: rvisor_rpc::DEFAULT_CONN_WINDOW,
        }
        .encode();
        c.frame(FRAME_HELLO, 0, 0, 0, 0, &hello);
        c.send();
        let (hdr, _) = c.read();
        assert!(hdr.frame_type == FRAME_HELLO && hdr.flags & FLAG_ACK != 0);
        c
    }

    fn frame(&mut self, frame_type: u8, flags: u8, method_id: u16, sid: u32, aux: u32, p: &[u8]) {
        let hdr = RpcHeader {
            frame_type,
            flags,
            method_id,
            stream_id: sid,
            payload_len: p.len() as u32,
            aux,
        };
        self.out.extend_from_slice(&hdr.encode());
        self.out.extend_from_slice(p);
    }

    fn open(&mut self, sid: u32, op: Opcode, data_flags: u16, body: &[u8]) {
        let flags = FLAG_HALF_CLOSE | FLAG_NO_META | rpc_flags(data_flags);
        self.frame(FRAME_OPEN, flags, method_id(op), sid, u32::MAX, body);
    }

    fn send(&mut self) {
        self.stream.write_all(&self.out).expect("write");
        self.out.clear();
    }

    fn read(&mut self) -> (RpcHeader, Vec<u8>) {
        let mut h = [0u8; 16];
        self.stream.read_exact(&mut h).expect("read header");
        let hdr = RpcHeader::decode(&h);
        let mut body = vec![0u8; hdr.payload_len as usize];
        self.stream.read_exact(&mut body).expect("read body");
        (hdr, body)
    }

    /// Read until every stream in `sids` has its reply and, if `ping`, the `PING(ACK)`;
    /// returns `Ok(body)` or `Err(status)` per stream.
    fn replies(&mut self, sids: &[u32], mut ping: bool) -> HashMap<u32, Result<Vec<u8>, u32>> {
        let mut got = HashMap::new();
        while got.len() < sids.len() || ping {
            let (hdr, body) = self.read();
            match hdr.frame_type {
                FRAME_PING if hdr.flags & FLAG_ACK != 0 => ping = false,
                FRAME_DATA if hdr.flags & FLAG_END_STREAM != 0 && hdr.aux == 0 => {
                    got.insert(hdr.stream_id, Ok(body));
                }
                FRAME_END_STREAM => {
                    got.insert(hdr.stream_id, Err(hdr.aux));
                }
                other => panic!("unexpected frame type {other}"),
            }
        }
        got
    }
}

fn i64_body(reply: &Result<Vec<u8>, u32>) -> i64 {
    i64::from_le_bytes(reply.as_ref().expect("ok reply")[..8].try_into().unwrap())
}

#[test]
fn burst_cut_by_a_ping_commits_both_segments_in_order() {
    let dir = TempDir::new("ping-cut");
    let (server, log) = wal_server(&dir);
    let mut c = connect(&server);
    let cnt = create(&mut c, ObjectKind::Counter, "c");
    call(&mut c, Opcode::CounterAdd, &counter_add_body(cnt, 0), true).expect("warm");
    let add = counter_add_body(cnt, 1);
    let mut get = BinWriter::new();
    get.write_u64(cnt);
    let mut raw = RawConn::connect(&server);
    for sid in [1, 3, 5] {
        raw.open(sid, Opcode::CounterAdd, FLAG_DURABLE, &add);
    }
    raw.frame(FRAME_PING, 0, 0, 0, 42, &[]);
    for sid in [7, 9, 11] {
        raw.open(sid, Opcode::CounterAdd, FLAG_DURABLE, &add);
    }
    raw.open(13, Opcode::CounterGet, 0, get.as_slice());
    let before = log.sync_count();
    raw.send();
    let got = raw.replies(&[1, 3, 5, 7, 9, 11, 13], true);
    let values: Vec<i64> = [1, 3, 5, 7, 9, 11, 13]
        .iter()
        .map(|sid| i64_body(&got[sid]))
        .collect();
    assert_eq!(values, [1, 2, 3, 4, 5, 6, 6]);
    // The PING ends a segment, so each half commits on its own.
    assert!(
        log.sync_count() - before >= 2,
        "{}",
        log.sync_count() - before
    );
}

#[test]
fn cancel_of_a_held_burst_member_is_not_applied() {
    let dir = TempDir::new("cancel-member");
    let server = start(wal_service(&dir));
    let mut c = connect(&server);
    let cnt = create(&mut c, ObjectKind::Counter, "c");
    let add = counter_add_body(cnt, 1);
    let mut get = BinWriter::new();
    get.write_u64(cnt);
    let mut raw = RawConn::connect(&server);
    raw.open(1, Opcode::CounterAdd, FLAG_DURABLE, &add);
    raw.open(3, Opcode::CounterAdd, FLAG_DURABLE, &add);
    raw.frame(FRAME_CANCEL, 0, 0, 1, RpcStatus::Cancelled as u32, &[]);
    raw.open(5, Opcode::CounterAdd, FLAG_DURABLE, &add);
    raw.open(7, Opcode::CounterGet, 0, get.as_slice());
    raw.send();
    let got = raw.replies(&[1, 3, 5, 7], false);
    assert_eq!(got[&1], Err(RpcStatus::Cancelled as u32));
    assert_eq!(
        [3, 5, 7].map(|sid| i64_body(&got[&sid])),
        [1, 2, 2],
        "the cancelled write is not applied"
    );
}

#[test]
fn direct_parked_ring_fetch_cancels_cleanly_via_cancel_stream_and_frame_cancel() {
    let server = start(DataService::in_memory());
    let mut c = connect(&server);
    let ring = create(&mut c, ObjectKind::Ring, "rc");
    let tail = ring_tail(&mut c, ring);

    let mut fetch = BinWriter::new();
    fetch.write_u64(ring);
    fetch.write_str("");
    fetch.write_u64(tail);
    fetch.write_u32(1);
    fetch.write_u32(0);
    fetch.write_u32(30_000);

    // 1. Cancel a direct-parked RingFetch via Opcode::CancelStream, then verify a
    // subsequent RingStats on the same connection succeeds without hanging.
    let mut raw = RawConn::connect(&server);
    raw.open(1, Opcode::RingFetch, 0, fetch.as_slice());
    raw.send();
    thread::sleep(Duration::from_millis(20));

    let mut cancel_req = BinWriter::new();
    cancel_req.write_u64(1);
    raw.open(3, Opcode::CancelStream, 0, cancel_req.as_slice());
    let mut stats_req = BinWriter::new();
    stats_req.write_u64(ring);
    raw.open(5, Opcode::RingStats, 0, stats_req.as_slice());
    raw.send();
    let got = raw.replies(&[1, 3, 5], false);
    assert_eq!(got[&1], Err(RpcStatus::Cancelled as u32));
    assert!(got[&3].is_ok());
    assert!(got[&5].is_ok());

    // 2. Cancel a direct-parked RingFetch via RVRP FRAME_CANCEL (reaped by reaper).
    raw.open(7, Opcode::RingFetch, 0, fetch.as_slice());
    raw.send();
    thread::sleep(Duration::from_millis(20));
    raw.frame(FRAME_CANCEL, 0, 0, 7, RpcStatus::Cancelled as u32, &[]);
    raw.open(9, Opcode::RingStats, 0, stats_req.as_slice());
    raw.send();
    let got = raw.replies(&[7, 9], false);
    assert_eq!(got[&7], Err(RpcStatus::Cancelled as u32));
    assert!(got[&9].is_ok());
}

/// Minimal replicated `DataLog` whose leadership flag can flip to simulate a Raft follower or
/// stepped-down leader.
#[derive(Debug)]
struct StepDownLog {
    inner: LocalWalDataLog,
    leader: Arc<AtomicBool>,
}

impl DataLog for StepDownLog {
    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        self.inner.append(payload)
    }

    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        self.inner.append_batch(payloads)
    }

    fn replay_from(&self, after_index: u64) -> Result<Vec<DataLogEntry>, DataError> {
        self.inner.replay_from(after_index)
    }

    fn last_index(&self) -> u64 {
        self.inner.last_index()
    }

    fn leader_term(&self) -> LeaderTerm {
        self.inner.leader_term()
    }

    fn advance_leader_term(&self, min_term: LeaderTerm) -> Result<LeaderTerm, DataError> {
        self.inner.advance_leader_term(min_term)
    }

    fn compact_up_to(&self, index: u64) -> Result<(), DataError> {
        self.inner.compact_up_to(index)
    }

    fn flush(&self) -> Result<(), DataError> {
        self.inner.flush()
    }

    fn is_leader(&self) -> bool {
        self.leader.load(Ordering::Acquire)
    }

    fn is_replicated(&self) -> bool {
        true
    }
}

#[test]
fn stale_ok_direct_parked_ring_fetch_reaps_on_replicated_follower() {
    let leader = Arc::new(AtomicBool::new(true));
    let log = Arc::new(StepDownLog {
        inner: LocalWalDataLog::in_memory(),
        leader: Arc::clone(&leader),
    });
    let svc = DataService::open(
        DataServiceConfig::default(),
        log,
        Arc::new(MemoryStore::new()),
        Arc::new(SystemClock::new()),
    )
    .expect("open service");
    let server = start(svc);
    let mut c = connect(&server);
    let ring = create(&mut c, ObjectKind::Ring, "follower-ring");
    let tail = ring_tail(&mut c, ring);

    // Step down so `is_replicated() == true && !is_leader()`.
    leader.store(false, Ordering::Release);

    let mut stats_req = BinWriter::new();
    stats_req.write_u64(ring);

    // 1. Short-timeout FLAG_STALE_OK RingFetch must time out cleanly via tick_reaper()
    // (returning Ok with 0 items) and release AsyncGate for the next call.
    let mut short_fetch = BinWriter::new();
    short_fetch.write_u64(ring);
    short_fetch.write_str("");
    short_fetch.write_u64(tail);
    short_fetch.write_u32(1);
    short_fetch.write_u32(0);
    short_fetch.write_u32(80);

    let mut raw = RawConn::connect(&server);
    raw.stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("set read timeout");
    raw.open(1, Opcode::RingFetch, FLAG_STALE_OK, short_fetch.as_slice());
    raw.open(3, Opcode::RingStats, FLAG_STALE_OK, stats_req.as_slice());
    raw.send();
    let got = raw.replies(&[1, 3], false);
    assert!(got[&1].is_ok(), "timed-out stale_ok RingFetch reply");
    assert!(got[&3].is_ok(), "subsequent RingStats unblocked");

    // 2. Long-timeout FLAG_STALE_OK RingFetch cancelled by FRAME_CANCEL must also reap
    // on a follower / stepped-down leader without hanging.
    let mut long_fetch = BinWriter::new();
    long_fetch.write_u64(ring);
    long_fetch.write_str("");
    long_fetch.write_u64(tail);
    long_fetch.write_u32(1);
    long_fetch.write_u32(0);
    long_fetch.write_u32(30_000);

    raw.open(5, Opcode::RingFetch, FLAG_STALE_OK, long_fetch.as_slice());
    raw.send();
    thread::sleep(Duration::from_millis(20));
    raw.frame(FRAME_CANCEL, 0, 0, 5, RpcStatus::Cancelled as u32, &[]);
    raw.open(7, Opcode::RingStats, FLAG_STALE_OK, stats_req.as_slice());
    raw.send();
    let got = raw.replies(&[5, 7], false);
    assert_eq!(got[&5], Err(RpcStatus::Cancelled as u32));
    assert!(got[&7].is_ok());
}

#[test]
fn undecodable_member_refuses_ready_and_parked_direct_ring_fetches() {
    use rvisor_infra_data::DataRaftStateMachine;
    use rvisor_infra_log::raft::{
        BoundRaftNode, ClusterConfig, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
    };
    let bound = BoundRaftNode::bind_ephemeral().unwrap();
    let cfg = RaftConfig::new(
        1,
        ClusterConfig::voters_only(vec![(1, bound.addr)]),
        WalDurability::InMemory,
        None,
    );
    let node =
        Arc::new(RaftNode::spawn(cfg, DataRaftStateMachine::default(), Some(bound)).unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !node.is_leader() || node.read_index().is_err() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let svc = DataService::from_raft_node(
        DataServiceConfig::default(),
        node.clone(),
        HashMap::new(),
        Arc::new(MemoryStore::new()),
        Arc::new(SystemClock::new()),
    )
    .unwrap();
    let server = start(svc);
    let mut c = connect(&server);
    let ring = create(&mut c, ObjectKind::Ring, "direct");
    let mut items = BinWriter::new();
    items.write_u64(ring);
    items.write_u32(2);
    items.write_bytes(b"prefix");
    items.write_bytes(b"second");
    call(&mut c, Opcode::RingAppend, items.as_slice(), false).unwrap();
    let fetch = |from, wait| {
        let mut w = BinWriter::new();
        w.write_u64(ring);
        w.write_str("");
        w.write_u64(from);
        w.write_u32(1);
        w.write_u32(0);
        w.write_u32(wait);
        w.into_vec()
    };

    let mut raw = RawConn::connect(&server);
    raw.open(
        1,
        Opcode::RingFetch,
        FLAG_STALE_OK,
        &fetch(ring_tail(&mut c, ring), 2000),
    );
    // The same connection parses this ping only after registering the waiter.
    raw.frame(FRAME_PING, 0, 0, 0, 42, &[]);
    raw.send();
    let (ack, _) = raw.read();
    assert_eq!(
        (ack.frame_type, ack.flags & FLAG_ACK),
        (FRAME_PING, FLAG_ACK)
    );

    let bad = match node.propose(vec![255]) {
        Ok(receipt) => receipt.index,
        Err(rvisor_infra_log::raft::RaftError::StateMachineStopped(idx)) => idx,
        Err(other) => panic!("unexpected propose error: {other:?}"),
    };
    let ready = c
        .call_unary_slice(
            method_id(Opcode::RingFetch),
            &fetch(0, 0),
            &CallOptions::default().with_stale_ok(true),
        )
        .map(<[u8]>::to_vec)
        .map_err(from_rpc_error);
    let parked = raw.replies(&[1], false).remove(&1).unwrap();
    assert!(
        ready.is_err() && parked.is_err(),
        "ready {ready:?}, parked {parked:?}"
    );
    assert!(
        matches!(ready, Err(DataError::Draining(ref msg)) if msg.contains(&format!("index {bad}:")))
    );
    assert_eq!(parked, Err(RpcStatus::Draining as u32));
}

/// Local WAL that, once armed, answers `Timeout` to the next wait for a commit and keeps that
/// write unresolved until the test says what became of it.
struct UnknownOutcomeLog {
    inner: LocalWalDataLog,
    armed: AtomicBool,
    held: Mutex<HashMap<u64, UnresolvedSync>>,
}

impl UnknownOutcomeLog {
    fn open(dir: &TempDir) -> Arc<Self> {
        Arc::new(Self {
            inner: LocalWalDataLog::open(&dir.0, DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
            armed: AtomicBool::new(false),
            held: Mutex::new(HashMap::new()),
        })
    }

    fn held(&self) -> usize {
        self.held.lock().unwrap().len()
    }

    fn resolve(&self, outcome: UnresolvedSync) {
        for state in self.held.lock().unwrap().values_mut() {
            *state = outcome;
        }
    }
}

impl DataLog for UnknownOutcomeLog {
    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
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
    fn append_batch_enqueue(
        &self,
        payloads: &[Vec<u8>],
    ) -> Result<(Vec<u64>, u64), rvisor_infra_data::BatchEnqueueError> {
        self.inner.append_batch_enqueue(payloads)
    }
    fn wait_synced(&self, tok: u64) -> Result<(), DataError> {
        self.inner.wait_synced(tok)?;
        if self.armed.swap(false, Ordering::SeqCst) {
            self.held
                .lock()
                .unwrap()
                .insert(tok, UnresolvedSync::Pending);
            return Err(DataError::Timeout("injected: outcome unknown".into()));
        }
        Ok(())
    }
    fn is_unresolved(&self, tok: u64) -> bool {
        self.held.lock().unwrap().contains_key(&tok)
    }
    fn poll_unresolved(&self, tok: u64) -> UnresolvedSync {
        let mut held = self.held.lock().unwrap();
        let outcome = held.get(&tok).copied().unwrap_or(UnresolvedSync::Lost);
        if outcome != UnresolvedSync::Pending {
            held.remove(&tok);
        }
        outcome
    }
    fn forget_unresolved(&self, tok: u64) {
        self.held.lock().unwrap().remove(&tok);
    }
    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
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

fn counter_value(c: &mut SyncClientConn, cnt: u64) -> i64 {
    let resp = call(c, Opcode::CounterGet, &cnt.to_le_bytes(), false).expect("get");
    i64::from_le_bytes(resp[..8].try_into().unwrap())
}

fn add(c: &mut SyncClientConn, cnt: u64, delta: i64) -> Result<i64, DataError> {
    call(c, Opcode::CounterAdd, &counter_add_body(cnt, delta), true)
        .map(|resp| i64::from_le_bytes(resp[..8].try_into().unwrap()))
}

/// A counter at 1 with one more add of 10 answered `Timeout` and held unresolved by the log.
fn counter_with_an_unresolved_add(
    dir: &TempDir,
) -> (Arc<UnknownOutcomeLog>, DataRpcServer, SyncClientConn, u64) {
    let log = UnknownOutcomeLog::open(dir);
    let server = start(service_on(Arc::clone(&log) as Arc<dyn DataLog>));
    let mut c = connect(&server);
    let cnt = create(&mut c, ObjectKind::Counter, "c");
    assert_eq!(add(&mut c, cnt, 1).expect("first add"), 1);
    log.armed.store(true, Ordering::SeqCst);
    let err = add(&mut c, cnt, 10).expect_err("the wait for the commit ran out");
    assert!(matches!(err, DataError::Timeout(_)), "{err:?}");
    assert_eq!(log.held(), 1, "the write is parked, not dropped");
    assert_eq!(
        counter_value(&mut c, cnt),
        1,
        "not applied while unresolved"
    );
    (log, server, c, cnt)
}

#[test]
fn a_write_answered_timeout_is_applied_in_its_place_once_the_log_says_it_committed() {
    let dir = TempDir::new("unknown-committed");
    let (log, _server, mut c, cnt) = counter_with_an_unresolved_add(&dir);
    log.resolve(UnresolvedSync::Committed(0));
    assert_eq!(add(&mut c, cnt, 100).expect("later add"), 111);
    assert_eq!(counter_value(&mut c, cnt), 111);
    assert_eq!(log.held(), 0);
}

#[test]
fn a_write_answered_timeout_is_dropped_once_the_log_says_it_was_lost() {
    let dir = TempDir::new("unknown-lost");
    let (log, _server, mut c, cnt) = counter_with_an_unresolved_add(&dir);
    log.resolve(UnresolvedSync::Lost);
    assert_eq!(add(&mut c, cnt, 100).expect("later add"), 101);
    assert_eq!(counter_value(&mut c, cnt), 101);
    assert_eq!(log.held(), 0);
}

#[test]
fn a_later_write_is_not_applied_ahead_of_one_whose_outcome_is_unknown() {
    let dir = TempDir::new("unknown-order");
    let (log, server, mut c, cnt) = counter_with_an_unresolved_add(&dir);
    let later = thread::spawn({
        let mut c2 = connect(&server);
        move || add(&mut c2, cnt, 100)
    });
    thread::sleep(Duration::from_millis(150));
    assert!(
        !later.is_finished(),
        "answered ahead of the unresolved write"
    );
    assert_eq!(counter_value(&mut c, cnt), 1);
    log.resolve(UnresolvedSync::Committed(0));
    assert_eq!(later.join().unwrap().expect("later add"), 111);
    assert_eq!(counter_value(&mut c, cnt), 111);
}

#[test]
fn a_log_that_commits_inside_enqueue_has_its_write_applied_once_across_a_takeover() {
    let log = Arc::new(StepDownLog {
        inner: LocalWalDataLog::in_memory(),
        leader: Arc::new(AtomicBool::new(true)),
    });
    log.advance_leader_term(LeaderTerm(1)).unwrap();
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(SystemClock::new()),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(
            ObjectKind::Counter,
            "replay",
            "count",
        ))
        .unwrap()
        .object_id;
    let mut req = BinWriter::new();
    req.write_u64(oid);
    req.write_i64(1);
    let mut out = BinWriter::new();
    svc.dispatch_frame(Opcode::CounterAdd, 0, 1, req.into_vec(), &mut out)
        .0
        .unwrap();
    assert_eq!(BinReader::new(out.as_slice()).read_i64().unwrap(), 1);
    log.advance_leader_term(LeaderTerm(2)).unwrap();
    svc.dispatch_frame(
        Opcode::CounterGet,
        0,
        2,
        oid.to_le_bytes().to_vec(),
        &mut out,
    )
    .0
    .unwrap();
    assert_eq!(BinReader::new(out.as_slice()).read_i64().unwrap(), 1);
}
