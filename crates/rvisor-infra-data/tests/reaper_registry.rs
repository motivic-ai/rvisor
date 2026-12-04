#![forbid(unsafe_code)]

//! Tests for `DataService::tick_reaper` active-object registry (#1802):
//! - Idle catalog ticks do not visit idle objects (counted via `reaper_visit_count`).
//! - Deleted objects leave no unbounded entries behind.
//! - Seeded mixed-operation invariant tests (single-node with WAL replay & snapshot restore,
//!   plus 3-node Raft with leader failover & snapshot restore): after every step, every object
//!   a full-catalog pass would visit is registered in `ReaperRegistry`.
//! - End-to-end expiry across every tickable condition without any periodic full-catalog safety
//!   net.
//! - WAL replay registers what it replays; a snapshot restore and a put racing the tick leave
//!   nothing that can expire unregistered.

use std::collections::HashMap;
use std::fs;
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::proto::{BinReader, BinWriter, LockMode};
use rvisor_infra_data::rpc::{method_id, rpc_flags};
use rvisor_infra_data::{
    BoundAddress, Clock, CreateOrOpenReq, DataClient, DataError, DataLog, DataRaftStateMachine,
    DataRpcHandler, DataRpcServer, DataServer, DataService, DataServiceConfig, DurabilityMode,
    FLAG_DURABLE, FLAG_STALE_OK, ListenEndpoint, LocalWalDataLog, ManualClock, ObjectKind, Opcode,
    RaftDataLog,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_protocol::LeaderTerm;
use rvisor_rpc::{
    FLAG_ACK, FLAG_HALF_CLOSE, FLAG_NO_META, FRAME_CANCEL, FRAME_DATA, FRAME_HELLO, FRAME_OPEN,
    FrameHeader as RpcHeader, HelloPayload, RvrpServer, RvrpServerConfig,
};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-data-reaper-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn usize(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

fn dispatch_ok(svc: &DataService, op: Opcode, flags: u16, req: &BinWriter) -> Vec<u8> {
    let mut out = BinWriter::with_capacity(256);
    let (res, _) = svc.dispatch_frame(op, flags, 0, req.as_slice().to_vec(), &mut out);
    res.unwrap_or_else(|e| panic!("dispatch {op:?} failed: {e:?}"));
    out.into_vec()
}

fn dispatch_raw(
    svc: &DataService,
    op: Opcode,
    flags: u16,
    req: &BinWriter,
) -> Result<Vec<u8>, DataError> {
    let mut out = BinWriter::with_capacity(256);
    let (res, _) = svc.dispatch_frame(op, flags, 0, req.as_slice().to_vec(), &mut out);
    res.map(|()| out.into_vec())
}

struct RvrpClient {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    sid: u32,
    resp: Vec<u8>,
}

impl RvrpClient {
    fn connect(addr: SocketAddr) -> Self {
        let s = TcpStream::connect(addr).expect("rvrp connect");
        s.set_nodelay(true).expect("nodelay");
        s.set_read_timeout(Some(Duration::from_secs(15)))
            .expect("read timeout");
        s.set_write_timeout(Some(Duration::from_secs(15)))
            .expect("write timeout");
        let w = s.try_clone().expect("clone tcp");
        let mut c = Self {
            reader: BufReader::new(s),
            writer: BufWriter::new(w),
            sid: 1,
            resp: Vec::new(),
        };
        let hello = HelloPayload {
            min_version: rvisor_rpc::MIN_PROTOCOL_VERSION,
            max_version: rvisor_rpc::CURRENT_PROTOCOL_VERSION,
            max_message_bytes: 4 * 1024 * 1024,
            initial_stream_window: rvisor_rpc::DEFAULT_STREAM_WINDOW,
            initial_conn_window: rvisor_rpc::DEFAULT_CONN_WINDOW,
        }
        .encode();
        c.write_frame(FRAME_HELLO, 0, 0, 0, 0, &hello);
        c.flush();
        let hdr = c.read_frame();
        assert!(hdr.frame_type == FRAME_HELLO && hdr.flags & FLAG_ACK != 0);
        c
    }

    fn write_frame(&mut self, ty: u8, flags: u8, method: u16, sid: u32, aux: u32, p: &[u8]) {
        let hdr = RpcHeader {
            frame_type: ty,
            flags,
            method_id: method,
            stream_id: sid,
            payload_len: p.len() as u32,
            aux,
        };
        self.writer.write_all(&hdr.encode()).expect("rvrp write");
        self.writer.write_all(p).expect("rvrp write");
    }

    fn send(&mut self, op: Opcode, flags: u16, payload: &[u8]) -> u32 {
        let sid = self.sid;
        self.sid += 2;
        let f = FLAG_HALF_CLOSE | FLAG_NO_META | rpc_flags(flags);
        self.write_frame(FRAME_OPEN, f, method_id(op), sid, u32::MAX, payload);
        sid
    }

    fn send_cancel(&mut self, sid: u32) {
        self.write_frame(FRAME_CANCEL, 0, 0, sid, 0, &[]);
        self.flush();
    }

    fn flush(&mut self) {
        self.writer.flush().expect("rvrp flush");
    }

    fn read_frame(&mut self) -> RpcHeader {
        let mut h = [0u8; 16];
        self.reader.read_exact(&mut h).expect("rvrp read header");
        let hdr = RpcHeader::decode(&h);
        self.resp.clear();
        self.resp.resize(hdr.payload_len as usize, 0);
        self.reader
            .read_exact(&mut self.resp)
            .expect("rvrp read body");
        hdr
    }

    fn ping_barrier(&mut self) {
        let mut bw = BinWriter::with_capacity(8);
        bw.write_u64(0x1802);
        let sid = self.send(Opcode::Ping, 0, bw.as_slice());
        self.flush();
        loop {
            let hdr = self.read_frame();
            if hdr.stream_id == sid {
                assert_eq!(hdr.frame_type, FRAME_DATA);
                assert_eq!(hdr.aux, 0);
                return;
            }
        }
    }
}

fn open_in_memory(clock: &Arc<ManualClock>) -> Arc<DataService> {
    let svc = DataService::open(
        DataServiceConfig::default(),
        Arc::new(LocalWalDataLog::in_memory()),
        Arc::new(MemoryStore::new()),
        Arc::clone(clock) as Arc<dyn Clock>,
    )
    .expect("open");
    svc.start_serving().expect("start serving");
    Arc::new(svc)
}

fn create(svc: &DataService, kind: ObjectKind, name: &str) -> u64 {
    svc.create_or_open_internal(CreateOrOpenReq::named(kind, "ns", name))
        .expect("create")
        .object_id
}

fn queue_put(
    svc: &DataService,
    qid: u64,
    max_wait_ms: u64,
    flags: u16,
) -> Result<Vec<u8>, DataError> {
    let mut w = BinWriter::with_capacity(64);
    w.write_u64(qid);
    w.write_u64(max_wait_ms);
    w.write_u32(1);
    w.write_bytes(b"m");
    dispatch_raw(svc, Opcode::QueuePut, flags, &w)
}

/// Claims up to 16 messages for an hour and returns their delivery ids.
fn queue_get(svc: &DataService, qid: u64) -> Vec<u64> {
    let mut w = BinWriter::with_capacity(64);
    w.write_u64(qid);
    w.write_str("c");
    w.write_u32(16);
    w.write_u32(0);
    w.write_u64(3_600_000);
    w.write_u8(0);
    let Ok(resp) = dispatch_raw(svc, Opcode::QueueGet, 0, &w) else {
        return Vec::new();
    };
    let mut r = BinReader::new(&resp);
    (0..r.read_u32().unwrap())
        .map(|_| {
            let did = r.read_u64().unwrap();
            r.read_u64().unwrap();
            r.read_u32().unwrap();
            r.read_bytes_slice().unwrap();
            did
        })
        .collect()
}

fn queue_ack(svc: &DataService, qid: u64, did: u64) {
    let mut w = BinWriter::with_capacity(32);
    w.write_u64(qid);
    w.write_u32(1);
    w.write_u64(did);
    let _ = dispatch_raw(svc, Opcode::QueueAck, 0, &w);
}

/// `(queued, in_flight, total_expired)`.
fn queue_counts(svc: &DataService, qid: u64) -> Result<(u64, u64, u64), DataError> {
    let mut w = BinWriter::with_capacity(8);
    w.write_u64(qid);
    let resp = dispatch_raw(svc, Opcode::QueueStats, 0, &w)?;
    let mut r = BinReader::new(&resp);
    let queued = r.read_u64()?;
    let in_flight = r.read_u64()?;
    for _ in 0..3 {
        r.read_u64()?;
    }
    r.read_u8()?;
    r.read_opt_u64()?;
    Ok((queued, in_flight, r.read_u64()?))
}

fn lock_acquire(svc: &DataService, lid: u64, holder: &str, ttl_ms: u64) -> Result<u64, DataError> {
    let mut w = BinWriter::with_capacity(64);
    w.write_u64(lid);
    w.write_str(holder);
    w.write_u8(LockMode::Exclusive as u8);
    w.write_u64(ttl_ms);
    w.write_u32(0);
    let resp = dispatch_raw(svc, Opcode::LockAcquire, 0, &w)?;
    BinReader::new(&resp).read_u64()
}

fn lock_release(svc: &DataService, lid: u64, holder: &str, token: u64) {
    let mut w = BinWriter::with_capacity(64);
    w.write_u64(lid);
    w.write_str(holder);
    w.write_u64(token);
    dispatch_ok(svc, Opcode::LockRelease, 0, &w);
}

/// Stops a scope's helper threads when the test body leaves it, by a failed assertion included.
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn assert_coverage(svc: &DataService, ctx: &str) {
    let rep = svc.reaper_verify_coverage();
    assert!(rep.is_complete(), "reaper coverage gap at {ctx}: {rep:?}");
}

#[test]
fn idle_catalog_ticks_without_visiting_objects() {
    let clock = Arc::new(ManualClock::new(10_000));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                dict_scan_index_idle_ms: 5_000,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .expect("open"),
    );
    svc.start_serving().expect("start serving");

    let kinds = [
        ObjectKind::Dict,
        ObjectKind::Counter,
        ObjectKind::Ring,
        ObjectKind::Queue,
        ObjectKind::Lock,
        ObjectKind::RLock,
        ObjectKind::RWLock,
        ObjectKind::Future,
    ];
    let mut queue_id = 0u64;
    let mut lock_id = 0u64;
    let mut dict_id = 0u64;
    for i in 0..10_000usize {
        let kind = kinds[i % kinds.len()];
        let mut req = CreateOrOpenReq::named(kind, format!("ns-{}", i / 500), format!("o-{i}"));
        if kind == ObjectKind::Ring {
            req.capacity = 1;
        }
        let resp = svc.create_or_open_internal(req).expect("create");
        if kind == ObjectKind::Queue && queue_id == 0 {
            queue_id = resp.object_id;
        } else if kind == ObjectKind::Lock && lock_id == 0 {
            lock_id = resp.object_id;
        } else if kind == ObjectKind::Dict && dict_id == 0 {
            dict_id = resp.object_id;
        }
    }

    // Idle catalog: 20 ticks must visit 0 objects.
    let visited = svc.reaper_visit_count();
    for _ in 0..20 {
        svc.tick_reaper();
    }
    assert_eq!(svc.reaper_visit_count(), visited);
    assert_coverage(&svc, "10k idle catalog");

    // Activate exactly 3 objects: 1 queue lease, 1 lock TTL, 1 dict scan index.
    let mut w = BinWriter::with_capacity(64);
    w.write_u64(queue_id);
    w.write_u64(0);
    w.write_u32(1);
    w.write_bytes(b"hello");
    dispatch_ok(&svc, Opcode::QueuePut, 0, &w);

    w.clear();
    w.write_u64(queue_id);
    w.write_str("c1");
    w.write_u32(1);
    w.write_u32(0);
    w.write_u64(5_000);
    w.write_u8(0);
    let get_resp = dispatch_ok(&svc, Opcode::QueueGet, 0, &w);
    let mut r = BinReader::new(&get_resp);
    assert_eq!(r.read_u32().unwrap(), 1);
    let did = r.read_u64().unwrap();

    w.clear();
    w.write_u64(lock_id);
    w.write_str("h1");
    w.write_u8(LockMode::Exclusive as u8);
    w.write_u64(5_000);
    w.write_u32(0);
    let acq_resp = dispatch_ok(&svc, Opcode::LockAcquire, 0, &w);
    let mut r = BinReader::new(&acq_resp);
    let tok = r.read_u64().unwrap();

    w.clear();
    w.write_u64(dict_id);
    w.write_u32(1);
    w.write_bytes(b"k1");
    w.write_bytes(b"v1");
    dispatch_ok(&svc, Opcode::DictPut, 0, &w);

    w.clear();
    w.write_u64(dict_id);
    w.write_bytes(b"");
    w.write_opt_bytes(None);
    w.write_u32(10);
    w.write_u32(16);
    dispatch_ok(&svc, Opcode::DictScan, 0, &w);

    assert_coverage(&svc, "3 active out of 10k");

    // One tick must visit exactly those 3 active objects, not the 9,997 idle ones.
    let visited = svc.reaper_visit_count();
    svc.tick_reaper();
    assert_eq!(svc.reaper_visit_count() - visited, 3);

    // Ack queue, release lock, advance clock past dict idle -> ticks drop them and stop visiting.
    w.clear();
    w.write_u64(queue_id);
    w.write_u32(1);
    w.write_u64(did);
    dispatch_ok(&svc, Opcode::QueueAck, 0, &w);

    w.clear();
    w.write_u64(lock_id);
    w.write_str("h1");
    w.write_u64(tok);
    dispatch_ok(&svc, Opcode::LockRelease, 0, &w);

    clock.advance_ms(6_000);
    svc.tick_reaper(); // unregisters all 3
    let visited = svc.reaper_visit_count();
    for _ in 0..10 {
        svc.tick_reaper();
    }
    assert_eq!(svc.reaper_visit_count(), visited);
    assert_coverage(&svc, "back to idle after unregister");

    // Deleted objects leave no entries behind.
    let mut to_delete = Vec::new();
    for i in 0..200u64 {
        let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Lock, "ns", 0);
        req.ttl_ms = 5_000;
        let lid = svc
            .create_or_open_internal(req)
            .expect("create eph lock")
            .object_id;
        w.clear();
        w.write_u64(lid);
        w.write_str(&format!("h-{i}"));
        w.write_u8(LockMode::Exclusive as u8);
        w.write_u64(5_000);
        w.write_u32(0);
        dispatch_ok(&svc, Opcode::LockAcquire, 0, &w);
        to_delete.push(lid);
    }
    for oid in to_delete {
        w.clear();
        w.write_u64(oid);
        dispatch_ok(&svc, Opcode::DeleteObject, 0, &w);
    }
    svc.tick_reaper();
    let rep = svc.reaper_verify_coverage();
    assert!(rep.is_complete());
    assert_eq!(rep.registered_local, 0);
    assert_eq!(rep.registered_leader, 0);
    assert_eq!(rep.registered_standalone, 0);
}

fn run_single_node_invariant_seed(seed: u64) {
    let dir = TempDirGuard::new(&format!("inv-single-{seed}"));
    let wal_path = dir.path().join("data.wal");
    let clock = Arc::new(ManualClock::new(100_000));
    let cfg = DataServiceConfig {
        dict_scan_index_idle_ms: 1_000,
        ..DataServiceConfig::default()
    };
    let wal =
        Arc::new(LocalWalDataLog::open(&wal_path, DurabilityMode::WalBuffered).expect("open wal"));
    let svc = Arc::new(
        DataService::open(
            cfg.clone(),
            wal,
            Arc::new(MemoryStore::new()),
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .expect("open svc"),
    );
    let mut rvrp_srv = RvrpServer::start(
        RvrpServerConfig::default(),
        Arc::new(DataRpcHandler::new(Arc::clone(&svc)).expect("start serving for rvrp")),
    )
    .expect("start rvrp");
    let mut rvrp_cli = RvrpClient::connect(rvrp_srv.addr());

    let mut rng = Rng::new(seed);
    let mut queues: Vec<u64> = Vec::new();
    let mut queue_dids: HashMap<u64, Vec<u64>> = HashMap::new();
    let mut locks: Vec<u64> = Vec::new();
    let mut lock_tokens: HashMap<u64, Vec<(String, u64)>> = HashMap::new();
    let mut rings: Vec<u64> = Vec::new();
    let mut dicts: Vec<u64> = Vec::new();
    let mut others: Vec<u64> = Vec::new();
    let mut sessions: Vec<u64> = Vec::new();
    let mut parked_ring_streams: Vec<(u64, u32)> = Vec::new();
    let mut seq = 0u64;
    let mut w = BinWriter::with_capacity(256);

    // Seed initial objects of every kind (including standalone ephemerals).
    for kind in [
        ObjectKind::Queue,
        ObjectKind::Lock,
        ObjectKind::RLock,
        ObjectKind::RWLock,
        ObjectKind::Ring,
        ObjectKind::Dict,
        ObjectKind::Future,
        ObjectKind::Counter,
    ] {
        seq += 1;
        let req = CreateOrOpenReq::named(kind, "ns", format!("init-{seq}"));
        let oid = svc
            .create_or_open_internal(req)
            .expect("init create")
            .object_id;
        match kind {
            ObjectKind::Queue => queues.push(oid),
            ObjectKind::Lock | ObjectKind::RLock | ObjectKind::RWLock => locks.push(oid),
            ObjectKind::Ring => rings.push(oid),
            ObjectKind::Dict => dicts.push(oid),
            _ => others.push(oid),
        }
        assert_coverage(&svc, &format!("seed={seed} init kind={kind:?}"));
    }

    for step in 0..160usize {
        if step == 40 {
            // 270 claimed messages and a peek: builds `in_flight_by_seq`, which the tick drops
            // once it is idle.
            let qid = create(&svc, ObjectKind::Queue, "peek-q");
            queues.push(qid);
            w.clear();
            w.write_u64(qid);
            w.write_u64(0);
            w.write_u32(270);
            for _ in 0..270 {
                w.write_bytes(b"p");
            }
            dispatch_ok(&svc, Opcode::QueuePut, 0, &w);
            w.clear();
            w.write_u64(qid);
            w.write_str("peek-c");
            w.write_u32(270);
            w.write_u32(0);
            w.write_u64(60_000);
            w.write_u8(0);
            dispatch_ok(&svc, Opcode::QueueGet, 0, &w);
            w.clear();
            w.write_u64(qid);
            w.write_opt_u64(None);
            w.write_u32(32);
            w.write_u32(16);
            dispatch_ok(&svc, Opcode::QueuePeek, 0, &w);
            assert_coverage(&svc, &format!("seed={seed} step={step} peek index"));
        }
        let op = rng.usize(16);
        match op {
            // 0: Create named, session-ephemeral, or standalone-ephemeral object
            0 => {
                seq += 1;
                let kinds = [
                    ObjectKind::Queue,
                    ObjectKind::Lock,
                    ObjectKind::RLock,
                    ObjectKind::RWLock,
                    ObjectKind::Ring,
                    ObjectKind::Dict,
                    ObjectKind::Future,
                    ObjectKind::Counter,
                ];
                let kind = kinds[rng.usize(kinds.len())];
                let mode = rng.usize(3);
                let req = if mode == 0 {
                    CreateOrOpenReq::named(kind, "ns", format!("obj-{seq}"))
                } else if mode == 1 && !sessions.is_empty() {
                    let sid = sessions[rng.usize(sessions.len())];
                    CreateOrOpenReq::ephemeral(kind, "ns", sid)
                } else {
                    let ttl = 200 + (rng.next_u64() % 1_500);
                    let mut r = CreateOrOpenReq::ephemeral(kind, "ns", 0);
                    r.ttl_ms = ttl;
                    r
                };
                if let Ok(resp) = svc.create_or_open_internal(req) {
                    let oid = resp.object_id;
                    match kind {
                        ObjectKind::Queue => queues.push(oid),
                        ObjectKind::Lock | ObjectKind::RLock | ObjectKind::RWLock => {
                            locks.push(oid)
                        }
                        ObjectKind::Ring => rings.push(oid),
                        ObjectKind::Dict => dicts.push(oid),
                        _ => others.push(oid),
                    }
                }
            }
            // 1: Delete a random object
            1 => {
                let bucket = rng.usize(5);
                let target = match bucket {
                    0 if queues.len() > 1 => Some(queues.swap_remove(rng.usize(queues.len()))),
                    1 if locks.len() > 1 => Some(locks.swap_remove(rng.usize(locks.len()))),
                    2 if rings.len() > 1 => Some(rings.swap_remove(rng.usize(rings.len()))),
                    3 if dicts.len() > 1 => Some(dicts.swap_remove(rng.usize(dicts.len()))),
                    4 if !others.is_empty() => Some(others.swap_remove(rng.usize(others.len()))),
                    _ => None,
                };
                if let Some(oid) = target {
                    w.clear();
                    w.write_u64(oid);
                    let _ = dispatch_raw(&svc, Opcode::DeleteObject, 0, &w);
                    queue_dids.remove(&oid);
                    lock_tokens.remove(&oid);
                }
            }
            // 2: QueuePut (mix of durable/non-durable and max_wait_ms = 0 or > 0)
            2 if !queues.is_empty() => {
                let qid = queues[rng.usize(queues.len())];
                let max_wait_ms = if rng.usize(2) == 0 {
                    150 + (rng.next_u64() % 800)
                } else {
                    0
                };
                let count = 1 + (rng.usize(4) as u32);
                let flags = if rng.usize(2) == 0 { FLAG_DURABLE } else { 0 };
                w.clear();
                w.write_u64(qid);
                w.write_u64(max_wait_ms);
                w.write_u32(count);
                for i in 0..count {
                    w.write_bytes(format!("msg-{step}-{i}").as_bytes());
                }
                let _ = dispatch_raw(&svc, Opcode::QueuePut, flags, &w);
            }
            // 3: QueueGet with visibility lease
            3 if !queues.is_empty() => {
                let qid = queues[rng.usize(queues.len())];
                let vis_ms = 200 + (rng.next_u64() % 1_000);
                w.clear();
                w.write_u64(qid);
                w.write_str("c1");
                w.write_u32(2);
                w.write_u32(0);
                w.write_u64(vis_ms);
                w.write_u8(0);
                if let Ok(resp) = dispatch_raw(&svc, Opcode::QueueGet, 0, &w) {
                    let mut r = BinReader::new(&resp);
                    let n = r.read_u32().unwrap_or(0);
                    let list = queue_dids.entry(qid).or_default();
                    for _ in 0..n {
                        let did = r.read_u64().unwrap();
                        let _seq = r.read_u64().unwrap();
                        let _att = r.read_u32().unwrap();
                        let _body = r.read_bytes_slice().unwrap();
                        list.push(did);
                    }
                }
            }
            // 4: QueueAck
            4 if !queues.is_empty() => {
                let qid = queues[rng.usize(queues.len())];
                if let Some(dids) = queue_dids.get_mut(&qid)
                    && let Some(did) = dids.pop()
                {
                    let flags = if rng.usize(2) == 0 { FLAG_DURABLE } else { 0 };
                    w.clear();
                    w.write_u64(qid);
                    w.write_u32(1);
                    w.write_u64(did);
                    let _ = dispatch_raw(&svc, Opcode::QueueAck, flags, &w);
                }
            }
            // 5: QueueNack
            5 if !queues.is_empty() => {
                let qid = queues[rng.usize(queues.len())];
                if let Some(dids) = queue_dids.get_mut(&qid)
                    && let Some(did) = dids.pop()
                {
                    w.clear();
                    w.write_u64(qid);
                    w.write_u32(1);
                    w.write_u64(did);
                    let _ = dispatch_raw(&svc, Opcode::QueueNack, 0, &w);
                }
            }
            // 6: QueuePeek
            6 if !queues.is_empty() => {
                let qid = queues[rng.usize(queues.len())];
                w.clear();
                w.write_u64(qid);
                w.write_opt_u64(None);
                w.write_u32(32);
                w.write_u32(16);
                let _ = dispatch_raw(&svc, Opcode::QueuePeek, 0, &w);
            }
            // 7: LockAcquire with TTL
            7 if !locks.is_empty() => {
                let lid = locks[rng.usize(locks.len())];
                let holder = format!("h-{}", rng.usize(3));
                let mode = if rng.usize(2) == 0 {
                    LockMode::Exclusive
                } else {
                    LockMode::Shared
                };
                let ttl_ms = 200 + (rng.next_u64() % 1_000);
                w.clear();
                w.write_u64(lid);
                w.write_str(&holder);
                w.write_u8(mode as u8);
                w.write_u64(ttl_ms);
                w.write_u32(0);
                if let Ok(resp) = dispatch_raw(&svc, Opcode::LockAcquire, 0, &w) {
                    let mut r = BinReader::new(&resp);
                    if let Ok(tok) = r.read_u64() {
                        lock_tokens.entry(lid).or_default().push((holder, tok));
                    }
                }
            }
            // 8: LockRelease
            8 if !locks.is_empty() => {
                let lid = locks[rng.usize(locks.len())];
                if let Some(list) = lock_tokens.get_mut(&lid)
                    && let Some((holder, tok)) = list.pop()
                {
                    w.clear();
                    w.write_u64(lid);
                    w.write_str(&holder);
                    w.write_u64(tok);
                    let _ = dispatch_raw(&svc, Opcode::LockRelease, 0, &w);
                }
            }
            // 9: RingFetch parked via RVRP (direct AsyncRingWaiter)
            9 if !rings.is_empty() => {
                let rid = rings[rng.usize(rings.len())];
                w.clear();
                w.write_u64(rid);
                w.write_str("");
                w.write_u64(1_000_000); // beyond tail so it parks
                w.write_u32(1);
                w.write_u32(0);
                w.write_u32(60_000);
                let sid = rvrp_cli.send(Opcode::RingFetch, 0, w.as_slice());
                rvrp_cli.ping_barrier();
                parked_ring_streams.push((rid, sid));
            }
            // 10: RingAppend or cancel parked ring stream
            10 if !rings.is_empty() => {
                if rng.usize(2) == 0 && !parked_ring_streams.is_empty() {
                    let (_, sid) =
                        parked_ring_streams.swap_remove(rng.usize(parked_ring_streams.len()));
                    rvrp_cli.send_cancel(sid);
                    rvrp_cli.ping_barrier();
                } else {
                    let rid = rings[rng.usize(rings.len())];
                    w.clear();
                    w.write_u64(rid);
                    w.write_u32(1);
                    w.write_bytes(b"event");
                    let _ = dispatch_raw(&svc, Opcode::RingAppend, 0, &w);
                }
            }
            // 11: DictPut + DictScan (builds warm scan index)
            11 if !dicts.is_empty() => {
                let did = dicts[rng.usize(dicts.len())];
                w.clear();
                w.write_u64(did);
                w.write_u32(2);
                w.write_bytes(format!("k-{step}-a").as_bytes());
                w.write_bytes(b"va");
                w.write_bytes(format!("k-{step}-b").as_bytes());
                w.write_bytes(b"vb");
                let _ = dispatch_raw(&svc, Opcode::DictPut, 0, &w);

                w.clear();
                w.write_u64(did);
                w.write_bytes(b"");
                w.write_opt_bytes(None);
                w.write_u32(10);
                w.write_u32(16);
                let _ = dispatch_raw(&svc, Opcode::DictScan, 0, &w);
            }
            // 12: Session open
            12 => {
                let ttl = 300 + (rng.next_u64() % 1_000);
                w.clear();
                w.write_u64(ttl);
                w.write_str(&format!("sess-{step}"));
                let resp = dispatch_ok(&svc, Opcode::OpenSession, 0, &w);
                let mut r = BinReader::new(&resp);
                let sid = r.read_u64().unwrap();
                sessions.push(sid);
            }
            // 13: Session close
            13 if !sessions.is_empty() => {
                let sid = sessions.swap_remove(rng.usize(sessions.len()));
                w.clear();
                w.write_u64(sid);
                let _ = dispatch_raw(&svc, Opcode::CloseSession, 0, &w);
            }
            // 14: Advance clock and tick reaper
            14 => {
                let dt = 100 + (rng.next_u64() % 1_200);
                clock.advance_ms(dt);
                svc.tick_reaper();
            }
            // 15: Snapshot round-trip onto a fresh DataService and verify coverage on restored!
            _ => {
                let snap = svc
                    .capture_frozen_snapshot(1, LeaderTerm(1))
                    .expect("capture snapshot")
                    .encode()
                    .expect("encode snapshot");
                let restored = DataService::open(
                    cfg.clone(),
                    Arc::new(LocalWalDataLog::in_memory()),
                    Arc::new(MemoryStore::new()),
                    Arc::clone(&clock) as Arc<dyn Clock>,
                )
                .expect("open restored");
                restored.restore_snapshot(&snap).expect("restore snapshot");
                assert_coverage(
                    &restored,
                    &format!("seed={seed} step={step} restored snapshot"),
                );
                restored.tick_reaper();
                assert_coverage(
                    &restored,
                    &format!("seed={seed} step={step} restored post-tick"),
                );
            }
        }

        // Core invariant: after EVERY step, every object a full pass would visit is registered!
        assert_coverage(&svc, &format!("seed={seed} step={step} op={op}"));
    }

    // What the registry is for, checked without `needs_tick`: once every timer has run out and
    // the reaper has ticked, no delivery is still claimed, every lock is free and no scan index
    // is left.
    clock.advance_ms(120_000);
    svc.tick_reaper();
    svc.tick_reaper();
    for &qid in &queues {
        match queue_counts(&svc, qid) {
            Ok((_, in_flight, _)) => assert_eq!(in_flight, 0, "seed={seed} queue {qid}"),
            Err(DataError::NotFound(_)) => {}
            Err(err) => panic!("seed={seed} queue {qid}: {err:?}"),
        }
    }
    for &lid in &locks {
        match lock_acquire(&svc, lid, "oracle", 1_000) {
            Ok(_) | Err(DataError::NotFound(_)) => {}
            Err(err) => panic!("seed={seed} lock {lid} is still held: {err:?}"),
        }
    }
    for &did in &dicts {
        assert!(
            svc.dict_scan_index_stats(did).is_none_or(|s| !s.has_index),
            "seed={seed} dict {did} kept its scan index"
        );
    }

    // Also verify disk WAL replay onto a brand new DataService preserves 100% coverage!
    drop(rvrp_cli);
    svc.signal_shutdown();
    rvrp_srv.shutdown();

    let replayed_wal = Arc::new(
        LocalWalDataLog::open(&wal_path, DurabilityMode::WalBuffered).expect("reopen wal"),
    );
    let replayed = DataService::open(
        cfg,
        replayed_wal,
        Arc::new(MemoryStore::new()),
        Arc::clone(&clock) as Arc<dyn Clock>,
    )
    .expect("replay open");
    assert_coverage(&replayed, &format!("seed={seed} wal replay startup"));
    clock.advance_ms(60_000);
    replayed.tick_reaper();
    assert_coverage(&replayed, &format!("seed={seed} wal replay post-tick"));
}

#[test]
fn seeded_mixed_ops_invariant_single_node() {
    if let Ok(raw) = std::env::var("REAPER_INVARIANT_SEED") {
        let seed: u64 = raw.parse().expect("valid REAPER_INVARIANT_SEED");
        run_single_node_invariant_seed(seed);
    } else {
        for seed in [101u64, 202, 303, 404, 505] {
            run_single_node_invariant_seed(seed);
        }
    }
}

struct RaftInvariantReplica {
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    raft_log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    svc: Arc<DataService>,
    rvrp: Option<RvrpServer>,
    rvrp_addr: SocketAddr,
}

impl Drop for RaftInvariantReplica {
    fn drop(&mut self) {
        self.svc.signal_shutdown();
        if let Some(mut rvrp) = self.rvrp.take() {
            rvrp.shutdown();
        }
        self.raft.shutdown();
    }
}

fn spawn_raft_invariant_cluster(
    label: &str,
    start_ms: u64,
) -> (
    TempDirGuard,
    Arc<ManualClock>,
    ClusterConfig,
    HashMap<NodeId, RaftInvariantReplica>,
) {
    let temp_dir = TempDirGuard::new(label);
    let clock = Arc::new(ManualClock::new(start_ms));
    let ids: [NodeId; 3] = [1, 2, 3];

    let mut bounds = Vec::with_capacity(3);
    let mut raft_addrs = Vec::with_capacity(3);
    for &id in &ids {
        let b = BoundRaftNode::bind_ephemeral().expect("bind raft");
        raft_addrs.push((id, b.addr));
        bounds.push(b);
    }
    let cluster_cfg = ClusterConfig::voters_only(raft_addrs);

    let mut replicas = HashMap::new();
    for (id, b) in ids.into_iter().zip(bounds) {
        let state_dir = temp_dir.path().join(format!("node-{id}"));
        let mut rcfg = RaftConfig::new(
            id,
            cluster_cfg.clone(),
            WalDurability::Fdatasync,
            Some(state_dir),
        );
        rcfg.heartbeat_interval_ms = 25;
        rcfg.election_timeout_min_ms = 250;
        rcfg.election_timeout_max_ms = 500;
        rcfg.check_quorum_timeout_ms = 2_000;
        let raft = Arc::new(
            RaftNode::spawn(rcfg, DataRaftStateMachine::new("us-east", 1), Some(b))
                .expect("spawn raft"),
        );
        let raft_log = Arc::new(RaftDataLog::from_node(Arc::clone(&raft)));
        let svc_cfg = DataServiceConfig {
            region_name: "us-east".into(),
            region_id: 1,
            dict_scan_index_idle_ms: 1_000,
            raft_compact_entries: 0, // we compact explicitly for deterministic testing
            ..DataServiceConfig::default()
        };
        let svc = Arc::new(
            DataService::with_raft_log(
                svc_cfg,
                Arc::clone(&raft_log),
                Arc::new(MemoryStore::new()),
                Arc::clone(&clock) as Arc<dyn Clock>,
            )
            .expect("open raft svc"),
        );
        let rvrp = RvrpServer::start(
            RvrpServerConfig::default(),
            Arc::new(DataRpcHandler::new(Arc::clone(&svc)).expect("start serving for rvrp")),
        )
        .expect("start rvrp");
        let rvrp_addr = rvrp.addr();
        replicas.insert(
            id,
            RaftInvariantReplica {
                raft,
                raft_log,
                svc,
                rvrp: Some(rvrp),
                rvrp_addr,
            },
        );
    }
    (temp_dir, clock, cluster_cfg, replicas)
}

fn wait_for_raft_leader(
    replicas: &HashMap<NodeId, RaftInvariantReplica>,
    exclude: Option<NodeId>,
    timeout: Duration,
) -> NodeId {
    let dl = Instant::now() + timeout;
    while Instant::now() < dl {
        for (&id, rep) in replicas {
            if exclude == Some(id) {
                continue;
            }
            if rep.raft_log.is_leader() && rep.svc.recover_leadership().is_ok() {
                return id;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for Raft leader (exclude={exclude:?})");
}

fn sync_all_replicas(replicas: &HashMap<NodeId, RaftInvariantReplica>) {
    for rep in replicas.values() {
        let _ = rep.svc.sync_from_log();
    }
}

#[test]
fn seeded_mixed_ops_invariant_raft_failover_and_snapshot() {
    let seed: u64 = std::env::var("REAPER_INVARIANT_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0x1802_BEEF);

    let (_dir, clock, _cluster_cfg, mut replicas) =
        spawn_raft_invariant_cluster(&format!("inv-raft-{seed}"), 500_000);
    let leader1 = wait_for_raft_leader(&replicas, None, Duration::from_secs(30));

    let mut rng = Rng::new(seed);
    let mut queues = Vec::new();
    let mut queue_dids: HashMap<u64, Vec<u64>> = HashMap::new();
    let mut locks = Vec::new();
    let mut lock_tokens: HashMap<u64, Vec<(String, u64)>> = HashMap::new();
    let mut rings = Vec::new();
    let mut dicts = Vec::new();
    let mut standalone_ids = Vec::new();
    let mut deletable_ids = Vec::new();
    let mut w = BinWriter::with_capacity(256);

    // 1. Seed mixed durable operations across all kinds on leader1.
    for step in 0..48usize {
        let lsvc = Arc::clone(&replicas[&leader1].svc);
        let op = step % 12;
        match op {
            0 => {
                // Create named queue, lock, ring, dict
                let kind = [
                    ObjectKind::Queue,
                    ObjectKind::Lock,
                    ObjectKind::Ring,
                    ObjectKind::Dict,
                ][(step / 12) % 4];
                let oid = lsvc
                    .create_or_open_internal(CreateOrOpenReq::named(
                        kind,
                        "ns",
                        format!("r-{step}"),
                    ))
                    .expect("create")
                    .object_id;
                match kind {
                    ObjectKind::Queue => queues.push(oid),
                    ObjectKind::Lock => locks.push(oid),
                    ObjectKind::Ring => rings.push(oid),
                    ObjectKind::Dict => dicts.push(oid),
                    _ => {}
                }
            }
            1 => {
                // Standalone ephemeral object (TTL 2,000 ms)
                let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Dict, "ns", 0);
                req.ttl_ms = 2_000;
                let oid = lsvc
                    .create_or_open_internal(req)
                    .expect("create standalone")
                    .object_id;
                standalone_ids.push(oid);
            }
            2 if !queues.is_empty() => {
                // Durable QueuePut with max_wait_ms > 0
                let qid = queues[rng.usize(queues.len())];
                w.clear();
                w.write_u64(qid);
                w.write_u64(2_500);
                w.write_u32(2);
                w.write_bytes(b"m1");
                w.write_bytes(b"m2");
                dispatch_ok(&lsvc, Opcode::QueuePut, FLAG_DURABLE, &w);
            }
            3 if !queues.is_empty() => {
                // Multi-reader QueueGet with visibility lease
                let qid = queues[rng.usize(queues.len())];
                w.clear();
                w.write_u64(qid);
                w.write_str("c1");
                w.write_u32(1);
                w.write_u32(0);
                w.write_u64(1_500);
                w.write_u8(0);
                if let Ok(resp) = dispatch_raw(&lsvc, Opcode::QueueGet, 0, &w) {
                    let mut r = BinReader::new(&resp);
                    let n = r.read_u32().unwrap_or(0);
                    let list = queue_dids.entry(qid).or_default();
                    for _ in 0..n {
                        let did = r.read_u64().unwrap();
                        let _seq = r.read_u64().unwrap();
                        let _att = r.read_u32().unwrap();
                        let _body = r.read_bytes_slice().unwrap();
                        list.push(did);
                    }
                }
            }
            4 if !locks.is_empty() => {
                // LockAcquire with 2,000 ms TTL
                let lid = locks[rng.usize(locks.len())];
                let holder = format!("h-{step}");
                w.clear();
                w.write_u64(lid);
                w.write_str(&holder);
                w.write_u8(LockMode::Exclusive as u8);
                w.write_u64(2_000);
                w.write_u32(0);
                if let Ok(resp) = dispatch_raw(&lsvc, Opcode::LockAcquire, 0, &w) {
                    let mut r = BinReader::new(&resp);
                    if let Ok(tok) = r.read_u64() {
                        lock_tokens.entry(lid).or_default().push((holder, tok));
                    }
                }
            }
            5 if !dicts.is_empty() => {
                // DictPut on leader + DictScan (FLAG_STALE_OK) on a follower!
                let did = dicts[rng.usize(dicts.len())];
                w.clear();
                w.write_u64(did);
                w.write_u32(1);
                w.write_bytes(format!("k-{step}").as_bytes());
                w.write_bytes(b"v");
                dispatch_ok(&lsvc, Opcode::DictPut, FLAG_DURABLE, &w);

                sync_all_replicas(&replicas);
                for (&id, rep) in &replicas {
                    if id != leader1 {
                        w.clear();
                        w.write_u64(did);
                        w.write_bytes(b"");
                        w.write_opt_bytes(None);
                        w.write_u32(10);
                        w.write_u32(16);
                        let _ = dispatch_raw(&rep.svc, Opcode::DictScan, FLAG_STALE_OK, &w);
                        assert_coverage(&rep.svc, &format!("follower {id} after DictScan"));
                    }
                }
            }
            6 if !rings.is_empty() => {
                // Park an async RingFetch (FLAG_STALE_OK) on a follower over RVRP!
                sync_all_replicas(&replicas);
                let rid = rings[rng.usize(rings.len())];
                let follower_id = replicas.keys().copied().find(|&id| id != leader1).unwrap();
                let mut cli = RvrpClient::connect(replicas[&follower_id].rvrp_addr);
                w.clear();
                w.write_u64(rid);
                w.write_str("");
                w.write_u64(999);
                w.write_u32(1);
                w.write_u32(0);
                w.write_u32(60_000);
                let _sid = cli.send(Opcode::RingFetch, FLAG_STALE_OK, w.as_slice());
                cli.ping_barrier();
                assert_coverage(
                    &replicas[&follower_id].svc,
                    &format!("follower {follower_id} with parked RingFetch"),
                );
                // Keep connection dropped cleanly; follower tick will clean up cancelled waiter.
                drop(cli);
                replicas[&follower_id].svc.tick_reaper();
            }
            7 if !queues.is_empty() => {
                // QueueAck or QueueNack
                let qid = queues[rng.usize(queues.len())];
                if let Some(dids) = queue_dids.get_mut(&qid)
                    && let Some(did) = dids.pop()
                {
                    let op = if rng.usize(2) == 0 {
                        Opcode::QueueAck
                    } else {
                        Opcode::QueueNack
                    };
                    w.clear();
                    w.write_u64(qid);
                    w.write_u32(1);
                    w.write_u64(did);
                    let _ = dispatch_raw(&lsvc, op, FLAG_DURABLE, &w);
                }
            }
            8 if !queues.is_empty() => {
                // QueuePeek
                let qid = queues[rng.usize(queues.len())];
                w.clear();
                w.write_u64(qid);
                w.write_opt_u64(None);
                w.write_u32(16);
                w.write_u32(16);
                let _ = dispatch_raw(&lsvc, Opcode::QueuePeek, 0, &w);
            }
            9 if !locks.is_empty() => {
                // LockRelease on half of acquired locks (leave some active for failover expiry)
                let lid = locks[rng.usize(locks.len())];
                if rng.usize(2) == 0
                    && let Some(list) = lock_tokens.get_mut(&lid)
                    && let Some((holder, tok)) = list.pop()
                {
                    w.clear();
                    w.write_u64(lid);
                    w.write_str(&holder);
                    w.write_u64(tok);
                    let _ = dispatch_raw(&lsvc, Opcode::LockRelease, 0, &w);
                }
            }
            10 => {
                // Create and delete a temporary object (exercises replicated delete cleanup)
                let oid = lsvc
                    .create_or_open_internal(CreateOrOpenReq::named(
                        ObjectKind::Counter,
                        "ns",
                        format!("tmp-{step}"),
                    ))
                    .expect("create tmp")
                    .object_id;
                deletable_ids.push(oid);
                if let Some(del_oid) = deletable_ids.pop() {
                    w.clear();
                    w.write_u64(del_oid);
                    let _ = dispatch_raw(&lsvc, Opcode::DeleteObject, 0, &w);
                }
            }
            _ => {
                // SessionOpen
                w.clear();
                w.write_u64(2_000);
                w.write_str(&format!("rsess-{step}"));
                let _ = dispatch_raw(&lsvc, Opcode::OpenSession, 0, &w);
            }
        }

        // Verify coverage on leader after EVERY step!
        assert_coverage(&lsvc, &format!("raft leader1 step={step}"));
    }

    // Sync followers and verify coverage on EVERY node before failover.
    sync_all_replicas(&replicas);
    for (&id, rep) in &replicas {
        assert_coverage(&rep.svc, &format!("pre-failover replica {id}"));
    }

    // 2. Compact Raft log on leader1 so a real snapshot exists, then verify snapshot restore
    //    into a fresh DataService preserves 100% coverage!
    let (applied_idx, _, _) = replicas[&leader1]
        .raft_log
        .compaction_status()
        .expect("compaction status");
    assert!(applied_idx > 1);
    replicas[&leader1]
        .raft_log
        .compact_up_to(applied_idx)
        .expect("compact_up_to");
    let (_, snap_bytes) = replicas[&leader1]
        .raft_log
        .state_snapshot()
        .expect("state_snapshot")
        .expect("snapshot present after compact");
    let fresh = DataService::open(
        DataServiceConfig::default(),
        Arc::new(LocalWalDataLog::in_memory()),
        Arc::new(MemoryStore::new()),
        Arc::clone(&clock) as Arc<dyn Clock>,
    )
    .expect("open fresh");
    fresh.restore_snapshot(&snap_bytes).expect("restore snap");
    assert_coverage(
        &fresh,
        "raft compacted snapshot restored into fresh service",
    );

    // 3. Shut down leader1 to force a real Raft leader change!
    replicas.remove(&leader1);
    let leader2 = wait_for_raft_leader(&replicas, Some(leader1), Duration::from_secs(30));
    assert_ne!(leader2, leader1);
    let l2_svc = Arc::clone(&replicas[&leader2].svc);
    assert_coverage(&l2_svc, "new leader2 immediately after failover");

    // 4. Advance clock past all TTLs (standalone 2s, lock 2s, queue max-wait 2.5s) and tick
    //    leader2: every expired standalone object, lock TTL, and queue max-wait must fire!
    clock.advance_ms(5_000);
    l2_svc.tick_reaper();
    assert_coverage(&l2_svc, "new leader2 after expiry tick");

    // Confirm standalone ephemeral objects created on leader1 were reaped on leader2!
    for oid in standalone_ids {
        w.clear();
        w.write_u64(oid);
        let del = dispatch_ok(&l2_svc, Opcode::DeleteObject, 0, &w);
        assert_eq!(
            del,
            vec![0],
            "standalone ephemeral {oid} should have been reaped by new leader2"
        );
    }

    // Confirm every lock granted on leader1 expired on leader2 and is now re-acquirable!
    for lid in locks {
        w.clear();
        w.write_u64(lid);
        w.write_str("post-failover-holder");
        w.write_u8(LockMode::Exclusive as u8);
        w.write_u64(5_000);
        w.write_u32(0);
        dispatch_ok(&l2_svc, Opcode::LockAcquire, 0, &w);
    }
    assert_coverage(&l2_svc, "new leader2 after post-failover lock acquires");
}

#[test]
fn reaper_expiry_without_safety_net_all_kinds() {
    // End-to-end test with the real 25 ms background reaper loop on DataServer + DataRpcServer
    // proving every tickable condition fires without any periodic full-catalog safety net.
    let clock = Arc::new(ManualClock::new(1_000_000));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                dict_scan_index_idle_ms: 500,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .expect("open"),
    );
    let data_srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind data srv")
        .spawn();
    let mut rpc_srv = DataRpcServer::start(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        DataRpcHandler::new(Arc::clone(&svc)).expect("start serving for rvrp"),
        16,
    )
    .expect("start rpc srv");
    let rpc_addr = match *rpc_srv.bound_addr() {
        BoundAddress::Tcp(a) => a,
        #[cfg(unix)]
        _ => panic!("expected tcp"),
    };
    let mut client = DataClient::connect(data_srv.bound_addr()).expect("connect");

    // 1. Standalone ephemeral object (TTL 400 ms)
    let mut standalone_req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "ns", 0);
    standalone_req.ttl_ms = 400;
    let standalone_id = client
        .create_or_open(&standalone_req)
        .expect("create standalone")
        .object_id;

    // 2. Lock with 400 ms TTL
    let lid = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "ns", "l1"))
        .expect("create lock")
        .object_id;
    let _g = client
        .lock_acquire(lid, "h1", LockMode::Exclusive, 400, 0)
        .expect("acq");

    // 3. One queue with a visibility lease (400 ms), another with a max_wait_ms message (400 ms)
    let qid = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q1"))
        .expect("create q")
        .object_id;
    client
        .queue_put_batch(qid, &[b"lease-msg"], false)
        .expect("put lease-msg");
    let leased = client
        .queue_get(qid, "c1", 1, 0, 400, false)
        .expect("get lease");
    assert_eq!(leased.len(), 1);

    let wait_qid = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q2"))
        .expect("create q2")
        .object_id;
    queue_put(&svc, wait_qid, 400, FLAG_DURABLE).expect("put wait-exp-msg");
    let mut w = BinWriter::with_capacity(64);

    // 4. Dict with warm scan index (idle 500 ms)
    let did = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns", "d1"))
        .expect("create dict")
        .object_id;
    client
        .dict_put(did, &[(&b"a"[..], &b"1"[..])], false)
        .expect("dict put");
    let _ = client
        .dict_scan(did, b"", None, 10, 16, false)
        .expect("scan");
    assert!(svc.dict_scan_index_stats(did).expect("stats").has_index);

    // 5. Ring with parked async waiter (short 150 ms real-time wait_ms -> expires via reaper!)
    let rid = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "ns", "r1"))
        .expect("create ring")
        .object_id;
    let mut rvrp_cli = RvrpClient::connect(rpc_addr);
    w.clear();
    w.write_u64(rid);
    w.write_str("");
    w.write_u64(0);
    w.write_u32(1);
    w.write_u32(0);
    w.write_u32(150); // real Instant deadline
    let ring_sid = rvrp_cli.send(Opcode::RingFetch, 0, w.as_slice());
    rvrp_cli.ping_barrier();

    // Advance ManualClock by 1,000 ms so all clock-based expiries become due and wait up to 2s
    // for the 25 ms background reaper loop to fire everything.
    clock.advance_ms(1_000);

    // Ring waiter should return empty batch on timeout (within ~250 ms).
    let hdr = rvrp_cli.read_frame();
    assert_eq!(hdr.stream_id, ring_sid);
    assert_eq!(hdr.frame_type, FRAME_DATA);
    assert_eq!(hdr.aux, 0);

    let dl = Instant::now() + Duration::from_secs(3);
    loop {
        let dict_dropped = !svc.dict_scan_index_stats(did).expect("stats").has_index;
        let standalone_gone = !client.delete_object(standalone_id).expect("del check");
        let qstats = client.queue_stats(qid).expect("qstats");
        let wait_qstats = client.queue_stats(wait_qid).expect("wait qstats");
        let lock_free = client
            .lock_acquire(lid, "h2", LockMode::Exclusive, 5_000, 0)
            .is_ok();
        if dict_dropped
            && standalone_gone
            && qstats.in_flight == 0
            && wait_qstats.total_expired == 1
            && lock_free
        {
            break;
        }
        assert!(
            Instant::now() < dl,
            "timed out waiting for background reaper: dict_dropped={dict_dropped} standalone_gone={standalone_gone} qstats={qstats:?} wait_qstats={wait_qstats:?} lock_free={lock_free}"
        );
        thread::sleep(Duration::from_millis(25));
    }

    drop(rvrp_cli);
    rpc_srv.shutdown();
    data_srv.shutdown();
}

#[test]
fn wal_replay_registers_queues_and_locks_that_can_expire() {
    let dir = TempDirGuard::new("wal-replay");
    let wal_path = dir.path().join("data.wal");
    let clock = Arc::new(ManualClock::new(100_000));
    let open = || {
        let svc = DataService::open(
            DataServiceConfig::default(),
            Arc::new(
                LocalWalDataLog::open(&wal_path, DurabilityMode::WalBuffered).expect("open wal"),
            ),
            Arc::new(MemoryStore::new()),
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .expect("open");
        svc.start_serving().expect("start serving");
        svc
    };

    let svc = open();
    let qid = create(&svc, ObjectKind::Queue, "q");
    let lid = create(&svc, ObjectKind::Lock, "l");
    queue_put(&svc, qid, 10_000, FLAG_DURABLE).expect("put");
    lock_acquire(&svc, lid, "h1", 10_000).expect("acquire");
    svc.signal_shutdown();
    drop(svc);

    let replayed = open();
    let rep = replayed.reaper_verify_coverage();
    assert!(rep.is_complete(), "{rep:?}");
    assert_eq!(rep.full_scan_leader, 2, "{rep:?}");

    clock.advance_ms(20_000);
    replayed.tick_reaper();
    assert_eq!(queue_counts(&replayed, qid).expect("stats"), (0, 0, 1));
    lock_acquire(&replayed, lid, "h2", 1_000).expect("the replayed lease ran out");
}

#[test]
fn snapshot_restore_racing_the_tick_and_writers_keeps_restored_objects_registered() {
    let clock = Arc::new(ManualClock::new(100_000));
    let svc = open_in_memory(&clock);
    let queues: Vec<u64> = (0..16)
        .map(|i| create(&svc, ObjectKind::Queue, &format!("q{i}")))
        .collect();
    for &qid in &queues {
        queue_put(&svc, qid, 3_600_000, FLAG_DURABLE).expect("put");
    }
    let snap = svc
        .capture_frozen_snapshot(1, LeaderTerm(1))
        .expect("capture snapshot")
        .encode()
        .expect("encode snapshot");

    // The tick and the writer hold entries the restore replaces. Neither may take a restored
    // entry out of the registry, or leave it marked registered when it is not. Each round ends
    // with a tick pass and a writer pass that began before the last restore.
    for round in 0..100 {
        let stop = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    svc.tick_reaper();
                }
            });
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    for &qid in &queues {
                        for did in queue_get(&svc, qid) {
                            queue_ack(&svc, qid, did);
                        }
                        let _ = queue_put(&svc, qid, 3_600_000, FLAG_DURABLE);
                    }
                }
            });
            let _stop = StopOnDrop(&stop);
            for _ in 0..4 {
                svc.restore_snapshot(&snap).expect("restore snapshot");
            }
        });
        assert_coverage(&svc, &format!("after round {round}"));
    }

    for &qid in &queues {
        queue_put(&svc, qid, 10, FLAG_DURABLE).expect("put after the race");
    }
    assert_coverage(&svc, "after the puts that follow the race");
    clock.advance_ms(7_200_000);
    svc.tick_reaper();
    for &qid in &queues {
        let (queued, in_flight, _) = queue_counts(&svc, qid).expect("stats");
        assert_eq!(
            (queued, in_flight),
            (0, 0),
            "queue {qid} kept a message past its wait"
        );
    }
}

#[test]
fn a_write_racing_the_tick_that_unregisters_its_object_leaves_it_registered() {
    let clock = Arc::new(ManualClock::new(100_000));
    let svc = open_in_memory(&clock);
    let qid = create(&svc, ObjectKind::Queue, "q");
    let lid = create(&svc, ObjectKind::Lock, "l");

    // After the write returns the object has something to expire. The tick may at that moment
    // be taking it out of the registry as idle; its re-check puts it back at once.
    let wait_registered = |what: &str, round: usize| {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !svc.reaper_verify_coverage().missing_leader.is_empty() {
            assert!(
                Instant::now() < deadline,
                "round {round}: {what} was left out of the registry"
            );
            std::hint::spin_loop();
        }
    };

    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                svc.tick_reaper();
            }
        });
        let _stop = StopOnDrop(&stop);
        let started = Instant::now();
        for round in 0..200_000 {
            if started.elapsed() > Duration::from_secs(10) {
                break;
            }
            queue_put(&svc, qid, 3_600_000, 0).expect("put");
            wait_registered("the queue", round);
            for did in queue_get(&svc, qid) {
                queue_ack(&svc, qid, did);
            }
            let token = lock_acquire(&svc, lid, "h", 3_600_000).expect("acquire");
            wait_registered("the lock", round);
            lock_release(&svc, lid, "h", token);
        }
    });
    assert_coverage(&svc, "after the race");
}

/// The same race on the local side of the registry. With an idle time of zero every tick drops
/// the dict's scan index and takes the dict out of the registry, while each scan builds the
/// index again. A dict left with an index and no registration would keep it for ever.
#[test]
fn a_scan_racing_the_tick_that_unregisters_its_dict_leaves_it_registered() {
    let clock = Arc::new(ManualClock::new(100_000));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                dict_scan_index_idle_ms: 0,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .expect("open"),
    );
    svc.start_serving().expect("start serving");
    let did = create(&svc, ObjectKind::Dict, "d");
    let mut w = BinWriter::with_capacity(64);
    w.write_u64(did);
    w.write_u32(1);
    w.write_bytes(b"k1");
    w.write_bytes(b"v1");
    dispatch_ok(&svc, Opcode::DictPut, 0, &w);
    w.clear();
    w.write_u64(did);
    w.write_bytes(b"");
    w.write_opt_bytes(None);
    w.write_u32(10);
    w.write_u32(16);
    let scan = w;

    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                svc.tick_reaper();
            }
        });
        let _stop = StopOnDrop(&stop);
        let started = Instant::now();
        for round in 0..200_000 {
            if started.elapsed() > Duration::from_secs(10) {
                break;
            }
            dispatch_ok(&svc, Opcode::DictScan, 0, &scan);
            let deadline = Instant::now() + Duration::from_secs(2);
            while !svc.reaper_verify_coverage().missing_local.is_empty() {
                assert!(
                    Instant::now() < deadline,
                    "round {round}: the dict has a scan index and is not in the registry"
                );
                std::hint::spin_loop();
            }
        }
    });
    assert_coverage(&svc, "after the race");
}
