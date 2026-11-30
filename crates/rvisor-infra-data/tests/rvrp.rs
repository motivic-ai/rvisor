#![forbid(unsafe_code)]

//! `DataService` behind `RvrpServer`: inline and parked calls, structured errors, pipelined
//! durable bursts, and long-poll wakeups, driven with `rvisor_rpc::SyncClientConn`.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::rpc::{from_rpc_error, method_id, to_rpc_error};
use rvisor_infra_data::{
    BinReader, BinWriter, BoundAddress, CreateOrOpenReq, CreateOrOpenResp, DataError,
    DataRpcHandler, DataRpcServer, DataService, DataServiceConfig, DurabilityMode, ListenEndpoint,
    LocalWalDataLog, ManualClock, ObjectKind, Opcode, SystemClock,
};
use rvisor_rpc::{CallOptions, ClientConn, ClientConnectConfig, SyncClientConn, UnaryCall};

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
fn queue_stats_v2_carries_the_oldest_queued_age_and_queue_stats_does_not() {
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

    let resp = call(&mut c, Opcode::QueueStatsV2, id.as_slice(), false).expect("stats v2");
    assert_eq!(resp.len(), 42);
    assert_eq!(resp[41], 0, "nothing queued: the age is absent");

    let mut put = BinWriter::new();
    put.write_u64(queue);
    put.write_u32(1);
    put.write_bytes(b"job");
    call(&mut c, Opcode::QueuePut, put.as_slice(), false).expect("put");
    clock.advance_ms(1_500);

    let v2 = call(&mut c, Opcode::QueueStatsV2, id.as_slice(), false).expect("stats v2");
    let mut r = BinReader::new(&v2[41..]);
    assert_eq!(r.read_opt_u64().unwrap(), Some(1_500));
    r.finish().unwrap();

    let v1 = call(&mut c, Opcode::QueueStats, id.as_slice(), false).expect("stats");
    assert_eq!(v1, &v2[..41]);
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
