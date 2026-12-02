#![forbid(unsafe_code)]

//! Benchmark for `DataService::tick_reaper`:
//! - Idle catalog ticks at 10,000 and 1,000,000 objects (same shape as `benches/object_scan.rs`).
//! - Active catalog ticks at 1,000,000 objects with 1,000 and 100,000 active objects
//!   (equal thirds: queues with visibility leases, locks with TTLs, rings with parked async
//!   waiters via `RvrpServer`).
//! - Create+Delete churn (4 threads) on a 1,000,000-object catalog while the background reaper
//!   runs every 25 ms.
//! - Hot-path operations for each kind that registers with the reaper:
//!   queue get+ack (multi-reader leases), lock acquire+release (TTLs), and ring long-poll
//!   (async park + append wake over `RVRP`).
//!
//! Usage:
//!   cargo bench -p rvisor-infra-data --bench reaper
//!   cargo bench -p rvisor-infra-data --bench reaper -- --smoke
//!   cargo bench -p rvisor-infra-data --bench reaper -- --only-idle
//!   cargo bench -p rvisor-infra-data --bench reaper -- --only-active
//!   cargo bench -p rvisor-infra-data --bench reaper -- --only-churn
//!   cargo bench -p rvisor-infra-data --bench reaper -- --only-hotpath

use std::collections::{BTreeSet, HashMap, HashSet};
use std::hint::black_box;
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Barrier, Mutex, RwLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_data::proto::{BinWriter, LockMode};
use rvisor_infra_data::rpc::{method_id, rpc_flags};
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataRpcHandler, DataRpcServer, DataServer, DataService,
    FastBuildHasher, ListenEndpoint, ObjectKind, Opcode,
};
use rvisor_rpc::{
    FLAG_ACK, FLAG_END_STREAM, FLAG_HALF_CLOSE, FLAG_NO_META, FRAME_DATA, FRAME_END_STREAM,
    FRAME_HELLO, FRAME_OPEN, FrameHeader as RpcHeader, HelloPayload, RvrpServer, RvrpServerConfig,
};

const IO_BUF: usize = 256 * 1024;
const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
struct Config {
    small_idle: usize,
    large_total: usize,
    active_counts: Vec<usize>,
    churn_ops_per_thread: usize,
    hot_queue_ops: usize,
    hot_lock_ops: usize,
    hot_ring_ops: usize,
    only_idle: bool,
    only_active: bool,
    only_churn: bool,
    only_hotpath: bool,
    only_design_model: bool,
    seed: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            small_idle: 10_000,
            large_total: 1_000_000,
            active_counts: vec![1_000, 100_000],
            churn_ops_per_thread: 10_000,
            hot_queue_ops: 50_000,
            hot_lock_ops: 50_000,
            hot_ring_ops: 20_000,
            only_idle: false,
            only_active: false,
            only_churn: false,
            only_hotpath: false,
            only_design_model: false,
            seed: 0x0EAB_EA00_1802_0001,
        }
    }
}

impl Config {
    fn smoke() -> Self {
        Self {
            small_idle: 1_000,
            large_total: 10_000,
            active_counts: vec![300, 3_000],
            churn_ops_per_thread: 500,
            hot_queue_ops: 2_000,
            hot_lock_ops: 2_000,
            hot_ring_ops: 1_000,
            ..Self::default()
        }
    }

    fn from_args() -> Self {
        let mut cfg = Self::default();
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--bench" => {}
                "--smoke" => {
                    let (oi, oa, oc, oh, od) = (
                        cfg.only_idle,
                        cfg.only_active,
                        cfg.only_churn,
                        cfg.only_hotpath,
                        cfg.only_design_model,
                    );
                    cfg = Self::smoke();
                    cfg.only_idle = oi;
                    cfg.only_active = oa;
                    cfg.only_churn = oc;
                    cfg.only_hotpath = oh;
                    cfg.only_design_model = od;
                }
                "--only-idle" => cfg.only_idle = true,
                "--only-active" => cfg.only_active = true,
                "--only-churn" => cfg.only_churn = true,
                "--only-hotpath" => cfg.only_hotpath = true,
                "--only-design-model" => cfg.only_design_model = true,
                "--total" => {
                    cfg.large_total = args
                        .next()
                        .expect("--total requires a value")
                        .parse()
                        .expect("invalid --total");
                }
                other => panic!("unknown argument: {other}"),
            }
        }
        cfg
    }

    fn run_all(&self) -> bool {
        !self.only_idle
            && !self.only_active
            && !self.only_churn
            && !self.only_hotpath
            && !self.only_design_model
    }
}

#[inline]
fn next_u64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn percentile_us(sorted_ns: &[u64], pct: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (((sorted_ns.len() - 1) as f64) * pct).round() as usize;
    sorted_ns[idx.min(sorted_ns.len() - 1)] as f64 / 1_000.0
}

struct RvrpConn {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    sid: u32,
    resp: Vec<u8>,
}

impl RvrpConn {
    fn connect(addr: SocketAddr) -> Self {
        let s = TcpStream::connect(addr).expect("rvrp connect");
        s.set_nodelay(true).expect("nodelay");
        s.set_read_timeout(Some(TIMEOUT)).expect("read timeout");
        s.set_write_timeout(Some(TIMEOUT)).expect("write timeout");
        let w = s.try_clone().expect("clone tcp");
        let mut c = Self {
            reader: BufReader::with_capacity(IO_BUF, s),
            writer: BufWriter::with_capacity(IO_BUF, w),
            sid: 1,
            resp: Vec::with_capacity(64 * 1024),
        };
        let hello = HelloPayload {
            min_version: rvisor_rpc::MIN_PROTOCOL_VERSION,
            max_version: rvisor_rpc::CURRENT_PROTOCOL_VERSION,
            max_message_bytes: 16 * 1024 * 1024,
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

    fn recv_ok(&mut self) -> (u32, &[u8]) {
        let hdr = self.read_frame();
        match hdr.frame_type {
            FRAME_DATA if hdr.flags & FLAG_END_STREAM != 0 && hdr.aux == 0 => {
                (hdr.stream_id, &self.resp)
            }
            FRAME_END_STREAM => panic!(
                "rvrp error status={} body={}",
                hdr.aux,
                String::from_utf8_lossy(&self.resp)
            ),
            other => panic!("unexpected rvrp frame type {other}"),
        }
    }

    fn call_ping(&mut self) {
        let mut bw = BinWriter::with_capacity(8);
        bw.write_u64(0xCAFE);
        let sid = self.send(Opcode::Ping, 0, bw.as_slice());
        self.flush();
        let (got_sid, _) = self.recv_ok();
        assert_eq!(got_sid, sid);
    }
}

fn ns_name(ns_idx: usize) -> String {
    format!("ns-{ns_idx:04}")
}

fn obj_name(idx: usize) -> String {
    format!("obj-{idx:06}")
}

/// Seed an idle catalog with the exact same kind distribution as `benches/object_scan.rs`
/// (50% Dict, 25% Counter, 25% Ring with capacity=1).
fn seed_idle_catalog(svc: &DataService, total: usize) -> f64 {
    let t0 = Instant::now();
    let per_ns = 1_000usize.min(total.max(1));
    let namespaces = total / per_ns;
    for ns_idx in 0..namespaces {
        let ns = ns_name(ns_idx);
        for i in 0..per_ns {
            let kind = match i & 3 {
                0 | 1 => ObjectKind::Dict,
                2 => ObjectKind::Counter,
                _ => ObjectKind::Ring,
            };
            let mut req = CreateOrOpenReq::named(kind, ns.clone(), obj_name(i));
            if kind == ObjectKind::Ring {
                req.capacity = 1;
            }
            svc.create_or_open_internal(req)
                .expect("seed create_or_open_internal");
        }
    }
    t0.elapsed().as_secs_f64() * 1_000.0
}

fn bench_reaper_tick(label: &str, svc: &DataService) {
    let mut ms: Vec<f64> = (0..5)
        .map(|_| {
            let t = Instant::now();
            svc.tick_reaper();
            t.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    ms.sort_by(f64::total_cmp);
    println!(
        "{label:<52} med {:8.4} ms  ({:.4}-{:.4}, 5 calls)",
        ms[2], ms[0], ms[4]
    );
}

fn bench_active_catalog(total: usize, active: usize) {
    let n_queues = active / 3;
    let n_locks = active / 3;
    let n_rings = active - n_queues - n_locks;
    let n_idle = total.saturating_sub(active);

    let svc = Arc::new(DataService::in_memory());
    let t0 = Instant::now();

    let mut queue_ids = Vec::with_capacity(n_queues);
    let mut lock_ids = Vec::with_capacity(n_locks);
    let mut ring_ids = Vec::with_capacity(n_rings);

    // 1. Create active queues, locks, rings.
    for i in 0..n_queues {
        let ns = format!("aq-{:03}", i / 1_000);
        let mut req = CreateOrOpenReq::named(ObjectKind::Queue, ns, format!("q-{i:06}"));
        req.capacity = 1;
        req.ttl_ms = 30_000;
        let resp = svc
            .create_or_open_internal(req)
            .expect("create active queue");
        queue_ids.push(resp.object_id);
    }
    for i in 0..n_locks {
        let ns = format!("al-{:03}", i / 1_000);
        let mut req = CreateOrOpenReq::named(ObjectKind::Lock, ns, format!("l-{i:06}"));
        req.ttl_ms = 30_000;
        let resp = svc
            .create_or_open_internal(req)
            .expect("create active lock");
        lock_ids.push(resp.object_id);
    }
    for i in 0..n_rings {
        let ns = format!("ar-{:03}", i / 1_000);
        let mut req = CreateOrOpenReq::named(ObjectKind::Ring, ns, format!("r-{i:06}"));
        req.capacity = 1;
        let resp = svc
            .create_or_open_internal(req)
            .expect("create active ring");
        ring_ids.push(resp.object_id);
    }

    // 2. Fill remaining idle objects.
    let per_ns = 1_000usize.min(n_idle.max(1));
    let idle_ns = n_idle / per_ns;
    for ns_idx in 0..idle_ns {
        let ns = ns_name(ns_idx);
        for i in 0..per_ns {
            let kind = match i & 3 {
                0 | 1 => ObjectKind::Dict,
                2 => ObjectKind::Counter,
                _ => ObjectKind::Ring,
            };
            let mut req = CreateOrOpenReq::named(kind, ns.clone(), obj_name(i));
            if kind == ObjectKind::Ring {
                req.capacity = 1;
            }
            svc.create_or_open_internal(req).expect("create idle");
        }
    }
    let rem = n_idle - idle_ns * per_ns;
    for i in 0..rem {
        svc.create_or_open_internal(CreateOrOpenReq::named(
            ObjectKind::Dict,
            "ns-rem",
            obj_name(i),
        ))
        .expect("create idle rem");
    }

    // 3. Activate queues (put 1 msg + get with 30s visibility lease) and locks (acquire 30s TTL)
    //    directly via dispatch_frame (no background reaper running).
    let mut req_buf = BinWriter::with_capacity(128);
    let mut out_buf = BinWriter::with_capacity(128);
    for &qid in &queue_ids {
        req_buf.clear();
        req_buf.write_u64(qid);
        req_buf.write_u64(0); // max_wait_ms
        req_buf.write_u32(1);
        req_buf.write_bytes(b"m");
        out_buf.clear();
        let (res, _) = svc.dispatch_frame(
            Opcode::QueuePut,
            0,
            0,
            req_buf.as_slice().to_vec(),
            &mut out_buf,
        );
        res.expect("queue put");

        req_buf.clear();
        req_buf.write_u64(qid);
        req_buf.write_str("c1");
        req_buf.write_u32(1); // max_items
        req_buf.write_u32(0); // wait_ms
        req_buf.write_u64(30_000); // visibility_timeout_ms
        req_buf.write_u8(0); // auto_ack = false
        out_buf.clear();
        let (res, _) = svc.dispatch_frame(
            Opcode::QueueGet,
            0,
            0,
            req_buf.as_slice().to_vec(),
            &mut out_buf,
        );
        res.expect("queue get");
    }
    for &lid in &lock_ids {
        req_buf.clear();
        req_buf.write_u64(lid);
        req_buf.write_str("h1");
        req_buf.write_u8(LockMode::Exclusive as u8);
        req_buf.write_u64(30_000); // ttl_ms
        req_buf.write_u32(0); // wait_ms
        out_buf.clear();
        let (res, _) = svc.dispatch_frame(
            Opcode::LockAcquire,
            0,
            0,
            req_buf.as_slice().to_vec(),
            &mut out_buf,
        );
        res.expect("lock acquire");
    }

    // 4. Activate rings via RvrpServer (without background reaper thread) by parking direct
    //    AsyncRingWaiters over multiplexed RVRP streams.
    let mut rvrp_srv = RvrpServer::start(
        RvrpServerConfig::default(),
        Arc::new(DataRpcHandler::new(Arc::clone(&svc))),
    )
    .expect("start rvrp server");
    let rvrp_addr = rvrp_srv.addr();

    let n_conns = 16usize.min(n_rings.max(1));
    let mut conns = Vec::with_capacity(n_conns);
    for _ in 0..n_conns {
        conns.push(RvrpConn::connect(rvrp_addr));
    }
    let chunk = n_rings.div_ceil(n_conns).max(1);
    for (conn, slice) in conns.iter_mut().zip(ring_ids.chunks(chunk)) {
        for &rid in slice {
            req_buf.clear();
            req_buf.write_u64(rid);
            req_buf.write_str("");
            req_buf.write_u64(0); // from_seq
            req_buf.write_u32(1); // max_items
            req_buf.write_u32(0); // max_bytes
            req_buf.write_u32(60_000); // wait_ms
            conn.send(Opcode::RingFetch, 0, req_buf.as_slice());
        }
        // Ping barrier on the same connection ensures every preceding RingFetch has parked.
        conn.call_ping();
    }

    let seed_ms = t0.elapsed().as_secs_f64() * 1e3;
    println!(
        "  seeded {total} objs ({active} active: {n_queues}Q/{n_locks}L/{n_rings}R) in {seed_ms:.1} ms"
    );

    bench_reaper_tick(
        &format!("Reaper tick, {total} objs ({active} active)"),
        &svc,
    );

    // Tear down connections before stopping server.
    drop(conns);
    svc.signal_shutdown();
    rvrp_srv.shutdown();
}

fn bench_create_delete_churn(total: usize, ops_per_thread: usize, seed: u64) {
    let svc = Arc::new(DataService::in_memory());
    let per_ns = 1_000usize.min(total.max(1));
    let namespaces = total / per_ns;
    let seed_ms = seed_idle_catalog(&svc, total);
    println!("\nseed_churn ({total} objects in {namespaces} ns): {seed_ms:.1} ms");

    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind churn srv")
        .spawn();
    let addr = srv.bound_addr().clone();

    let threads = 4usize;
    let barrier = Arc::new(Barrier::new(threads + 1));
    let mut handles = Vec::with_capacity(threads);
    for tid in 0..threads {
        let addr = addr.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut client = DataClient::connect(&addr).expect("churn connect");
            let mut rng = seed ^ ((tid as u64 + 17).wrapping_mul(0xBF58_476D_1CE4_E5B9));
            let pairs = ops_per_thread / 2;
            let mut lats = Vec::with_capacity(pairs * 2);
            barrier.wait();
            for seq in 0..pairs {
                let ns = ns_name((next_u64(&mut rng) as usize) % namespaces);
                let name = format!("churn-t{tid}-{seq:06}");
                let t0 = Instant::now();
                let created = client
                    .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, &ns, &name))
                    .expect("churn create");
                lats.push(t0.elapsed().as_nanos() as u64);

                let t1 = Instant::now();
                let deleted = client
                    .delete_object(created.object_id)
                    .expect("churn delete");
                assert!(deleted);
                lats.push(t1.elapsed().as_nanos() as u64);
            }
            lats
        }));
    }

    barrier.wait();
    let t_start = Instant::now();
    let mut all_lats = Vec::with_capacity(threads * ops_per_thread);
    for h in handles {
        all_lats.extend(h.join().expect("churn worker"));
    }
    let elapsed = t_start.elapsed().as_secs_f64();
    all_lats.sort_unstable();
    let ops_per_sec = all_lats.len() as f64 / elapsed;
    println!(
        "{:<52} {:>10.0} ops/s  p50={:>7.1}us  p99={:>7.1}us  max={:>8.1}us  (n={})",
        format!("Create+Delete churn ({total} objs, 4t, reaper on)"),
        ops_per_sec,
        percentile_us(&all_lats, 0.50),
        percentile_us(&all_lats, 0.99),
        percentile_us(&all_lats, 1.00),
        all_lats.len()
    );

    srv.shutdown();
}

fn bench_hot_paths(queue_ops: usize, lock_ops: usize, ring_ops: usize) {
    println!("\n--- Hot paths (registration overhead, background reaper running every 25 ms) ---");

    // 1. Queue get+ack (multi-reader, visibility lease on every get).
    {
        let svc = Arc::new(DataService::in_memory());
        let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
            .expect("bind queue hot srv")
            .spawn();
        let mut client = DataClient::connect(srv.bound_addr()).expect("connect");
        let mut req = CreateOrOpenReq::named(ObjectKind::Queue, "hot", "q");
        req.ttl_ms = 30_000;
        let qid = client.create_or_open(&req).expect("create q").object_id;

        // Pre-populate queue in batches of 256 so get+ack measures lease creation + ack directly.
        let payload = [0xABu8; 64];
        let batch: Vec<&[u8]> = vec![&payload; 256];
        let total_seed = queue_ops + 512;
        for _ in 0..total_seed.div_ceil(256) {
            client
                .queue_put_batch(qid, &batch, false)
                .expect("seed queue");
        }

        // Warmup
        for _ in 0..200.min(queue_ops) {
            let items = client
                .queue_get(qid, "c1", 1, 0, 30_000, false)
                .expect("warmup get");
            let did = items[0].delivery_id;
            client.queue_ack(qid, &[did], false).expect("warmup ack");
        }

        let mut lats = Vec::with_capacity(queue_ops);
        let t_start = Instant::now();
        for _ in 0..queue_ops {
            let t0 = Instant::now();
            let items = client
                .queue_get(qid, "c1", 1, 0, 30_000, false)
                .expect("hot get");
            let did = items[0].delivery_id;
            client.queue_ack(qid, &[did], false).expect("hot ack");
            lats.push(t0.elapsed().as_nanos() as u64);
            black_box(did);
        }
        let elapsed = t_start.elapsed().as_secs_f64();
        lats.sort_unstable();
        println!(
            "{:<52} {:>10.0} ops/s  p50={:>7.1}us  p99={:>7.1}us  max={:>8.1}us  (n={})",
            "Hot path: Queue get+ack (MR, 64B, 1 msg)",
            queue_ops as f64 / elapsed,
            percentile_us(&lats, 0.50),
            percentile_us(&lats, 0.99),
            percentile_us(&lats, 1.00),
            lats.len()
        );
        srv.shutdown();
    }

    // 2. Lock acquire+release (Exclusive, 30s TTL).
    {
        let svc = Arc::new(DataService::in_memory());
        let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
            .expect("bind lock hot srv")
            .spawn();
        let mut client = DataClient::connect(srv.bound_addr()).expect("connect");
        let mut req = CreateOrOpenReq::named(ObjectKind::Lock, "hot", "l");
        req.ttl_ms = 30_000;
        let lid = client.create_or_open(&req).expect("create lock").object_id;

        for _ in 0..200.min(lock_ops) {
            let g = client
                .lock_acquire(lid, "h1", LockMode::Exclusive, 30_000, 0)
                .expect("warmup acq");
            client
                .lock_release(lid, "h1", g.fencing_token)
                .expect("warmup rel");
        }

        let mut lats = Vec::with_capacity(lock_ops);
        let t_start = Instant::now();
        for _ in 0..lock_ops {
            let t0 = Instant::now();
            let g = client
                .lock_acquire(lid, "h1", LockMode::Exclusive, 30_000, 0)
                .expect("hot acq");
            client
                .lock_release(lid, "h1", g.fencing_token)
                .expect("hot rel");
            lats.push(t0.elapsed().as_nanos() as u64);
            black_box(g.fencing_token);
        }
        let elapsed = t_start.elapsed().as_secs_f64();
        lats.sort_unstable();
        println!(
            "{:<52} {:>10.0} ops/s  p50={:>7.1}us  p99={:>7.1}us  max={:>8.1}us  (n={})",
            "Hot path: Lock acquire+release (Exclusive, TTL)",
            lock_ops as f64 / elapsed,
            percentile_us(&lats, 0.50),
            percentile_us(&lats, 0.99),
            percentile_us(&lats, 1.00),
            lats.len()
        );
        srv.shutdown();
    }

    // 3. Ring long-poll (async park on RVRP + wake via RingAppend).
    {
        let svc = Arc::new(DataService::in_memory());
        let mut srv = DataRpcServer::start(
            ListenEndpoint::Tcp("127.0.0.1:0".into()),
            DataRpcHandler::new(Arc::clone(&svc)),
            64,
        )
        .expect("bind rvrp hot srv");
        let addr = match *srv.bound_addr() {
            rvisor_infra_data::BoundAddress::Tcp(a) => a,
            #[cfg(unix)]
            _ => panic!("expected tcp addr"),
        };
        let rid = svc
            .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Ring, "hot", "r"))
            .expect("create ring")
            .object_id;

        let mut reader = RvrpConn::connect(addr);
        let mut writer = RvrpConn::connect(addr);

        let mut fetch_req = BinWriter::with_capacity(48);
        let mut append_req = BinWriter::with_capacity(96);
        let payload = [0xCDu8; 64];

        let mut run_one = |seq: u64| {
            fetch_req.clear();
            fetch_req.write_u64(rid);
            fetch_req.write_str("");
            fetch_req.write_u64(seq);
            fetch_req.write_u32(1);
            fetch_req.write_u32(0);
            fetch_req.write_u32(5_000); // wait_ms -> parks AsyncRingWaiter
            let fsid = reader.send(Opcode::RingFetch, 0, fetch_req.as_slice());
            // Ping on the reader connection guarantees RingFetch has parked before append.
            reader.call_ping();

            append_req.clear();
            append_req.write_u64(rid);
            append_req.write_u32(1);
            append_req.write_bytes(&payload);
            let asid = writer.send(Opcode::RingAppend, 0, append_req.as_slice());
            writer.flush();
            let (got_a, _) = writer.recv_ok();
            assert_eq!(got_a, asid);

            let (got_f, body) = reader.recv_ok();
            assert_eq!(got_f, fsid);
            black_box(body.len());
        };

        let mut seq = 0u64;
        for _ in 0..200.min(ring_ops) {
            run_one(seq);
            seq += 1;
        }

        let mut lats = Vec::with_capacity(ring_ops);
        let t_start = Instant::now();
        for _ in 0..ring_ops {
            let t0 = Instant::now();
            run_one(seq);
            lats.push(t0.elapsed().as_nanos() as u64);
            seq += 1;
        }
        let elapsed = t_start.elapsed().as_secs_f64();
        lats.sort_unstable();
        println!(
            "{:<52} {:>10.0} ops/s  p50={:>7.1}us  p99={:>7.1}us  max={:>8.1}us  (n={})",
            "Hot path: Ring long-poll (RVRP park + wake, 64B)",
            ring_ops as f64 / elapsed,
            percentile_us(&lats, 0.50),
            percentile_us(&lats, 0.99),
            percentile_us(&lats, 1.00),
            lats.len()
        );
        drop(reader);
        drop(writer);
        srv.shutdown();
    }
}

fn bench_design_model(total: usize, active_counts: &[usize]) {
    println!("\n--- Design comparison & safety-net audit model (total={total}) ---");

    // 1. Cost of a hypothetical non-cloning full-catalog safety-net audit pass.
    let svc = Arc::new(DataService::in_memory());
    seed_idle_catalog(&svc, total);
    let mut audit_ms: Vec<f64> = (0..5)
        .map(|_| {
            let t = Instant::now();
            black_box(svc.reaper_full_scan_audit_pass());
            t.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    audit_ms.sort_by(f64::total_cmp);
    println!(
        "{:<52} med {:8.3} ms  ({:.3}-{:.3}, 5 calls)",
        format!("Safety-net non-cloning full scan ({total} idle)"),
        audit_ms[2],
        audit_ms[0],
        audit_ms[4]
    );
    drop(svc);

    // 2. Compare snapshot/resolve cost at 1M catalog for:
    //    - Candidate A (chosen): HashMap<u64, Weak<Entry>> (zero catalog.read())
    //    - Candidate B (issue sketch): HashSet<u64> + catalog.read() HashMap lookup per active id
    //    - Candidate C (expiry heap): BTreeSet<(u64, u64)> peek-only when nothing due vs
    //      100,000 per-op deadline updates (remove + insert under mutex).
    struct StubEntry(Mutex<u64>);
    let mut catalog_map: HashMap<u64, Arc<StubEntry>, FastBuildHasher> =
        HashMap::with_capacity_and_hasher(total, FastBuildHasher::new());
    for id in 1..=(total as u64) {
        catalog_map.insert(id, Arc::new(StubEntry(Mutex::new(id))));
    }
    let catalog = RwLock::new(catalog_map);

    for &active in active_counts {
        let step = (total / active.max(1)).max(1) as u64;
        let mut weak_reg: HashMap<u64, Weak<StubEntry>, FastBuildHasher> =
            HashMap::with_capacity_and_hasher(active, FastBuildHasher::new());
        let mut id_reg: HashSet<u64, FastBuildHasher> =
            HashSet::with_capacity_and_hasher(active, FastBuildHasher::new());
        let mut heap_reg: BTreeSet<(u64, u64)> = BTreeSet::new();
        {
            let cat = catalog.read().unwrap();
            for i in 0..active {
                let id = 1 + (i as u64) * step;
                if let Some(arc) = cat.get(&id) {
                    weak_reg.insert(id, Arc::downgrade(arc));
                    id_reg.insert(id);
                    heap_reg.insert((1_000_000 + id, id));
                }
            }
        }
        let weak_mu = Mutex::new(weak_reg);
        let id_mu = Mutex::new(id_reg);
        let heap_mu = Mutex::new(heap_reg);

        let mut weak_ms: Vec<f64> = (0..5)
            .map(|_| {
                let t = Instant::now();
                let entries: Vec<Arc<StubEntry>> = {
                    let g = weak_mu.lock().unwrap();
                    g.values().filter_map(Weak::upgrade).collect()
                };
                let mut sum = 0u64;
                for e in &entries {
                    sum = sum.wrapping_add(*e.0.lock().unwrap());
                }
                black_box(sum);
                t.elapsed().as_secs_f64() * 1e3
            })
            .collect();
        weak_ms.sort_by(f64::total_cmp);

        let mut id_ms: Vec<f64> = (0..5)
            .map(|_| {
                let t = Instant::now();
                let ids: Vec<u64> = id_mu.lock().unwrap().iter().copied().collect();
                let entries: Vec<Arc<StubEntry>> = {
                    let cat = catalog.read().unwrap();
                    ids.iter().filter_map(|id| cat.get(id).cloned()).collect()
                };
                let mut sum = 0u64;
                for e in &entries {
                    sum = sum.wrapping_add(*e.0.lock().unwrap());
                }
                black_box(sum);
                t.elapsed().as_secs_f64() * 1e3
            })
            .collect();
        id_ms.sort_by(f64::total_cmp);

        let mut heap_peek_ms: Vec<f64> = (0..5)
            .map(|_| {
                let t = Instant::now();
                let g = heap_mu.lock().unwrap();
                black_box(g.first().is_some_and(|&(exp, _)| exp <= 500_000));
                t.elapsed().as_secs_f64() * 1e3
            })
            .collect();
        heap_peek_ms.sort_by(f64::total_cmp);

        println!(
            "{:<52} med {:8.3} ms  ({:.3}-{:.3}, 5 calls)",
            format!("Model Active-Weak ({total} total, {active} active)"),
            weak_ms[2],
            weak_ms[0],
            weak_ms[4]
        );
        println!(
            "{:<52} med {:8.3} ms  ({:.3}-{:.3}, 5 calls)",
            format!("Model Active-ID+cat ({total} total, {active} active)"),
            id_ms[2],
            id_ms[0],
            id_ms[4]
        );
        println!(
            "{:<52} med {:8.3} ms  ({:.3}-{:.3}, 5 calls)",
            format!("Model Expiry-Heap peek ({total} total, {active} active)"),
            heap_peek_ms[2],
            heap_peek_ms[0],
            heap_peek_ms[4]
        );
    }

    // Measure 100k per-op heap update cost (remove old + insert new under global BTreeSet mutex)
    // vs 100k atomic gate checks (Acquire load) to show hot-path cost difference.
    let mut heap = BTreeSet::new();
    for i in 0..100_000u64 {
        heap.insert((1_000_000 + i, i));
    }
    let heap_mu = Mutex::new(heap);
    let mut upd_ns = Vec::with_capacity(5);
    for round in 0..5u64 {
        let t = Instant::now();
        let base = 1_000_000 + round * 100_000;
        let next = base + 100_000;
        for i in 0..100_000u64 {
            let mut g = heap_mu.lock().unwrap();
            g.remove(&(base + i, i));
            g.insert((next + i, i));
        }
        upd_ns.push(t.elapsed().as_nanos() as f64 / 100_000.0);
    }
    upd_ns.sort_by(f64::total_cmp);
    println!(
        "{:<52} med {:8.1} ns/op ({:.1}-{:.1}, 5x100k)",
        "Model Expiry-Heap per-op update (100k heap, 1t)", upd_ns[2], upd_ns[0], upd_ns[4]
    );
}

fn main() {
    let cfg = Config::from_args();
    println!(
        "=== rvisor-infra-data reaper bench (small_idle={}, large_total={}, active={:?}) ===",
        cfg.small_idle, cfg.large_total, cfg.active_counts
    );

    if cfg.run_all() || cfg.only_idle {
        let svc_small = Arc::new(DataService::in_memory());
        seed_idle_catalog(&svc_small, cfg.small_idle);
        bench_reaper_tick(
            &format!("Reaper tick, {} idle catalog", cfg.small_idle),
            &svc_small,
        );
        drop(svc_small);

        let svc_large = Arc::new(DataService::in_memory());
        let seed_ms = seed_idle_catalog(&svc_large, cfg.large_total);
        println!("  seeded {} idle objs in {seed_ms:.1} ms", cfg.large_total);
        bench_reaper_tick(
            &format!("Reaper tick, {} idle catalog", cfg.large_total),
            &svc_large,
        );
        drop(svc_large);
    }

    if cfg.run_all() || cfg.only_active {
        for &active in &cfg.active_counts {
            bench_active_catalog(cfg.large_total, active);
        }
    }

    if cfg.run_all() || cfg.only_churn {
        bench_create_delete_churn(cfg.large_total, cfg.churn_ops_per_thread, cfg.seed);
    }

    if cfg.run_all() || cfg.only_hotpath {
        bench_hot_paths(cfg.hot_queue_ops, cfg.hot_lock_ops, cfg.hot_ring_ops);
    }

    if cfg.only_design_model {
        bench_design_model(cfg.large_total, &cfg.active_counts);
    }
}
