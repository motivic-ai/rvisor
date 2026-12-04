#![forbid(unsafe_code)]

//! Same-run comparison of the data service over its own `RVDT` v2 server and over
//! `rvisor_rpc::RvrpServer` (`RVRP` v2) for the hot operations.
//!
//! Both servers run in this process over identical fresh `DataService`s; both clients are the
//! same shape (blocking socket, `BufWriter` pipelining, one reused receive buffer), so the
//! difference is the server runtime and framing.
//!
//! ```sh
//! cargo bench -p rvisor-infra-data --bench rvrp --features bench
//! ```

use std::env;
use std::fs;
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::longpoll_probe;
use rvisor_infra_data::proto::{BinReader, BinWriter, RawFrameHeader, read_raw_frame, write_frame};
use rvisor_infra_data::rpc::{method_id, rpc_flags};
use rvisor_infra_data::{
    BoundAddress, CreateOrOpenReq, CreateOrOpenResp, DataRpcHandler, DataRpcServer, DataServer,
    DataServerHandle, DataService, DataServiceConfig, DurabilityMode, FLAG_DURABLE, FrameHeader,
    ListenEndpoint, LocalWalDataLog, ObjectKind, Opcode, StatusCode, SystemClock,
};
use rvisor_rpc::{
    FLAG_ACK, FLAG_END_STREAM, FLAG_HALF_CLOSE, FLAG_NO_META, FRAME_DATA, FRAME_END_STREAM,
    FRAME_HELLO, FRAME_OPEN, FrameHeader as RpcHeader, HelloPayload,
};

const IO_BUF: usize = 256 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);
const TRIALS: usize = 6;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = env::temp_dir().join(format!(
            "rvisor-rvrp-bench-{tag}-{}-{}",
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

// ---------------------------------------------------------------------------
// Two same-shape wire clients
// ---------------------------------------------------------------------------

trait Wire: Send {
    fn send(&mut self, op: Opcode, flags: u16, payload: &[u8]);
    fn flush(&mut self);
    fn recv(&mut self) -> &[u8];

    fn call(&mut self, op: Opcode, flags: u16, payload: &[u8]) -> &[u8] {
        self.send(op, flags, payload);
        self.flush();
        self.recv()
    }
}

fn split(addr: SocketAddr) -> (BufReader<TcpStream>, BufWriter<TcpStream>) {
    let s = TcpStream::connect(addr).expect("connect");
    s.set_nodelay(true).expect("nodelay");
    s.set_read_timeout(Some(TIMEOUT)).expect("read timeout");
    s.set_write_timeout(Some(TIMEOUT)).expect("write timeout");
    let w = s.try_clone().expect("clone");
    (
        BufReader::with_capacity(IO_BUF, s),
        BufWriter::with_capacity(IO_BUF, w),
    )
}

struct Rvdt {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    sid: u64,
    resp: Vec<u8>,
}

impl Rvdt {
    fn connect(addr: SocketAddr) -> Self {
        let (reader, writer) = split(addr);
        Self {
            reader,
            writer,
            sid: 1,
            resp: Vec::with_capacity(IO_BUF),
        }
    }
}

impl Wire for Rvdt {
    fn send(&mut self, op: Opcode, flags: u16, payload: &[u8]) {
        let hdr = FrameHeader::request(op, flags, self.sid, payload.len() as u32);
        self.sid += 1;
        write_frame(&mut self.writer, &hdr, payload).expect("rvdt write");
    }

    fn flush(&mut self) {
        self.writer.flush().expect("rvdt flush");
    }

    fn recv(&mut self) -> &[u8] {
        let raw = read_raw_frame(&mut self.reader, &mut self.resp)
            .expect("rvdt read")
            .expect("rvdt eof");
        let hdr = raw.validate(true).expect("rvdt header");
        assert_eq!(hdr.status, StatusCode::Ok, "rvdt error status");
        &self.resp
    }
}

struct Rvrp {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    sid: u32,
    resp: Vec<u8>,
}

impl Rvrp {
    fn connect(addr: SocketAddr) -> Self {
        let (reader, writer) = split(addr);
        let mut c = Self {
            reader,
            writer,
            sid: 1,
            resp: Vec::with_capacity(IO_BUF),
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
}

impl Wire for Rvrp {
    fn send(&mut self, op: Opcode, flags: u16, payload: &[u8]) {
        let sid = self.sid;
        self.sid += 2;
        let f = FLAG_HALF_CLOSE | FLAG_NO_META | rpc_flags(flags);
        self.write_frame(FRAME_OPEN, f, method_id(op), sid, u32::MAX, payload);
    }

    fn flush(&mut self) {
        self.writer.flush().expect("rvrp flush");
    }

    fn recv(&mut self) -> &[u8] {
        let hdr = self.read_frame();
        match hdr.frame_type {
            FRAME_DATA if hdr.flags & FLAG_END_STREAM != 0 && hdr.aux == 0 => &self.resp,
            FRAME_END_STREAM => panic!(
                "rvrp error {}: {}",
                hdr.aux,
                String::from_utf8_lossy(&self.resp)
            ),
            other => panic!("unexpected rvrp frame type {other}"),
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Proto {
    Rvdt,
    Rvrp,
    /// `RVRP` with wire-durable bursts parked on the connection worker, the shape before
    /// `flush_durable_batch` ran for parked calls (two thread hops per wave).
    RvrpWorker,
    /// `RVRP` with `RingFetch` parked on the per-connection `ConnWorker` thread (the shape
    /// before direct `AsyncRingWaiter` registration).
    RvrpWorkerFetch,
    /// `RVRP` with `RingFetch` run inline on the event loop, long-poll wait included.
    RvrpInlineFetch,
}

const PROTOS: usize = 5;

impl Proto {
    fn name(self) -> &'static str {
        match self {
            Self::Rvdt => "RVDT",
            Self::Rvrp => "RVRP",
            Self::RvrpWorker => "RVRP-worker",
            Self::RvrpWorkerFetch => "RVRP-wk-fetch",
            Self::RvrpInlineFetch => "RVRP-inl-fetch",
        }
    }
}

enum Server {
    Rvdt(DataServerHandle),
    Rvrp(DataRpcServer),
}

impl Server {
    fn start(proto: Proto, service: DataService) -> Self {
        Self::start_with_max_conns(proto, service, 1024)
    }

    fn start_with_max_conns(proto: Proto, service: DataService, max_conns: usize) -> Self {
        let svc = Arc::new(service);
        let ep = ListenEndpoint::Tcp("127.0.0.1:0".into());
        match proto {
            Proto::Rvdt => Self::Rvdt(
                DataServer::bind(ep, svc)
                    .expect("bind rvdt")
                    .with_max_connections(max_conns)
                    .spawn(),
            ),
            Proto::Rvrp | Proto::RvrpWorker | Proto::RvrpWorkerFetch | Proto::RvrpInlineFetch => {
                let handler = DataRpcHandler::new(svc)
                    .expect("start serving for rvrp")
                    .durable_on_worker(proto == Proto::RvrpWorker)
                    .worker_ring_fetch(proto == Proto::RvrpWorkerFetch)
                    .inline_ring_fetch(proto == Proto::RvrpInlineFetch);
                Self::Rvrp(DataRpcServer::start(ep, handler, max_conns).expect("bind rvrp"))
            }
        }
    }

    fn addr(&self) -> SocketAddr {
        let bound = match self {
            Self::Rvdt(h) => h.bound_addr(),
            Self::Rvrp(s) => s.bound_addr(),
        };
        match bound {
            BoundAddress::Tcp(a) => *a,
            #[cfg(unix)]
            BoundAddress::Unix(_) => unreachable!(),
        }
    }

    fn connect(&self) -> Box<dyn Wire> {
        match self {
            Self::Rvdt(_) => Box::new(Rvdt::connect(self.addr())),
            Self::Rvrp(_) => Box::new(Rvrp::connect(self.addr())),
        }
    }
}

fn fdatasync_service(dir: &TempDir) -> DataService {
    let log =
        LocalWalDataLog::open(&dir.0, DurabilityMode::WalFdatasyncGroupCommit).expect("open wal");
    DataService::open(
        DataServiceConfig::default(),
        Arc::new(log),
        Arc::new(MemoryStore::new()),
        Arc::new(SystemClock::new()),
    )
    .expect("open service")
}

fn create(c: &mut dyn Wire, kind: ObjectKind, name: &str) -> u64 {
    let mut req = CreateOrOpenReq::named(kind, "bench", name);
    req.capacity = 65_536;
    req.max_bytes = 512 * 1024 * 1024;
    let mut w = BinWriter::new();
    req.encode(&mut w);
    let resp = c.call(Opcode::CreateOrOpenObject, 0, w.as_slice());
    CreateOrOpenResp::decode(&mut BinReader::new(resp))
        .expect("create resp")
        .object_id
}

// ---------------------------------------------------------------------------
// Measurement
// ---------------------------------------------------------------------------

#[derive(Copy, Clone)]
struct Res {
    rate: f64,
    p50_us: f64,
    p99_us: f64,
}

fn summarize(units: usize, elapsed: Duration, mut lats: Vec<u64>) -> Res {
    lats.sort_unstable();
    let pick = |pct: usize| lats[(lats.len() - 1) * pct / 100] as f64 / 1000.0;
    Res {
        rate: units as f64 / elapsed.as_secs_f64(),
        p50_us: pick(50),
        p99_us: pick(99),
    }
}

/// `conns` client threads each run `body(conn, sample_index)` `samples` times after `warmup`.
fn run_conns<F>(
    server: &Server,
    conns: usize,
    warmup: usize,
    samples: usize,
    units: usize,
    body: F,
) -> Res
where
    F: Fn(&mut dyn Wire, usize) + Sync,
{
    let start = Barrier::new(conns + 1);
    let end = Barrier::new(conns + 1);
    let (elapsed, lats) = thread::scope(|s| {
        let handles: Vec<_> = (0..conns)
            .map(|_| {
                let mut c = server.connect();
                let (start, end, body) = (&start, &end, &body);
                s.spawn(move || {
                    // Always reach both barriers so one failed client cannot hang the run.
                    let warm = catch_unwind(AssertUnwindSafe(|| {
                        for i in 0..warmup {
                            body(c.as_mut(), i);
                        }
                    }));
                    let mut lats = Vec::with_capacity(samples);
                    start.wait();
                    let run = warm.and_then(|()| {
                        catch_unwind(AssertUnwindSafe(|| {
                            for i in 0..samples {
                                let t = Instant::now();
                                body(c.as_mut(), i);
                                lats.push(t.elapsed().as_nanos() as u64);
                            }
                        }))
                    });
                    end.wait();
                    if let Err(e) = run {
                        resume_unwind(e);
                    }
                    lats
                })
            })
            .collect();
        start.wait();
        let t0 = Instant::now();
        end.wait();
        let elapsed = t0.elapsed();
        let lats: Vec<u64> = handles
            .into_iter()
            .flat_map(|h| h.join().expect("bench thread"))
            .collect();
        (elapsed, lats)
    });
    summarize(units * conns * samples, elapsed, lats)
}

fn dict_get_batch(proto: Proto) -> Res {
    const CONNS: usize = 16;
    const B: usize = 64;
    let server = Server::start(proto, DataService::in_memory());
    let dict = create(server.connect().as_mut(), ObjectKind::Dict, "d");
    let mut put = BinWriter::new();
    put.write_u64(dict);
    put.write_u32(B as u32);
    let mut get = BinWriter::new();
    get.write_u64(dict);
    get.write_u32(B as u32);
    for i in 0..B {
        let k = format!("key:{i:04}");
        put.write_bytes(k.as_bytes());
        put.write_bytes(&[0x33; 64]);
        get.write_bytes(k.as_bytes());
    }
    server.connect().call(Opcode::DictPut, 0, put.as_slice());
    run_conns(&server, CONNS, 200, 2_000, B, |c, _| {
        let resp = c.call(Opcode::DictGet, 0, get.as_slice());
        assert_eq!(u32::from_le_bytes(resp[..4].try_into().unwrap()), B as u32);
    })
}

fn dict_get_single(proto: Proto) -> Res {
    let server = Server::start(proto, DataService::in_memory());
    let dict = create(server.connect().as_mut(), ObjectKind::Dict, "d");
    let mut put = BinWriter::new();
    put.write_u64(dict);
    put.write_u32(1);
    put.write_bytes(b"k");
    put.write_bytes(&[0x33; 64]);
    server.connect().call(Opcode::DictPut, 0, put.as_slice());
    let mut get = BinWriter::new();
    get.write_u64(dict);
    get.write_u32(1);
    get.write_bytes(b"k");
    run_conns(&server, 1, 2_000, 20_000, 1, |c, _| {
        c.call(Opcode::DictGet, 0, get.as_slice());
    })
}

fn ring_append_pipe(proto: Proto) -> Res {
    const B: usize = 1024;
    const PIPE: usize = 8;
    let server = Server::start(proto, DataService::in_memory());
    let ring = create(server.connect().as_mut(), ObjectKind::Ring, "r");
    let mut req = BinWriter::new();
    req.write_u64(ring);
    req.write_u32(B as u32);
    for i in 0..B {
        req.write_bytes(&[(i & 0xFF) as u8; 64]);
    }
    run_conns(&server, 1, 8, 256, PIPE * B, |c, _| {
        for _ in 0..PIPE {
            c.send(Opcode::RingAppend, 0, req.as_slice());
        }
        c.flush();
        for _ in 0..PIPE {
            c.recv();
        }
    })
}

fn counter_add_durable(proto: Proto, conns: usize, pipe: usize, waves: usize) -> Res {
    let dir = TempDir::new("wal");
    let server = Server::start(proto, fdatasync_service(&dir));
    let counter = create(server.connect().as_mut(), ObjectKind::Counter, "c");
    let mut req = BinWriter::new();
    req.write_u64(counter);
    req.write_i64(1);
    let res = run_conns(&server, conns, 3, waves, pipe, |c, _| {
        for _ in 0..pipe {
            c.send(Opcode::CounterAdd, FLAG_DURABLE, req.as_slice());
        }
        c.flush();
        for _ in 0..pipe {
            let v = i64::from_le_bytes(c.recv()[..8].try_into().unwrap());
            assert!(v > 0);
        }
    });
    drop(server);
    res
}

/// One consumer parks in `RingFetch(wait_ms)` at the tail; a producer appends one item and
/// waits until the consumer has it. Latency is append-send to consumer wake-and-receive.
fn ring_fetch_longpoll(proto: Proto) -> Res {
    const CYCLES: usize = 3_000;
    let server = Server::start(proto, DataService::in_memory());
    let ring = create(server.connect().as_mut(), ObjectKind::Ring, "lp");
    let mut consumer = server.connect();
    let mut producer = server.connect();
    let mut stats = BinWriter::new();
    stats.write_u64(ring);
    let mut r = BinReader::new(producer.call(Opcode::RingStats, 0, stats.as_slice()));
    let _earliest = r.read_u64().expect("earliest");
    let tail = r.read_u64().expect("tail");
    let (tx, rx) = mpsc::channel::<u64>();
    let mut append = BinWriter::new();
    append.write_u64(ring);
    append.write_u32(1);
    append.write_bytes(&[7u8; 64]);
    thread::scope(|s| {
        s.spawn(move || {
            let mut cursor = tail;
            for _ in 0..CYCLES + 100 {
                let mut req = BinWriter::new();
                req.write_u64(ring);
                req.write_str("");
                req.write_u64(cursor);
                req.write_u32(1);
                req.write_u32(0);
                req.write_u32(5_000);
                let resp = consumer.call(Opcode::RingFetch, 0, req.as_slice());
                let mut r = BinReader::new(resp);
                cursor = r.read_u64().expect("next_seq");
                let _tail = r.read_u64();
                assert_eq!(r.read_u32().expect("count"), 1);
                tx.send(cursor).expect("signal");
            }
        });
        for _ in 0..100 {
            producer.call(Opcode::RingAppend, 0, append.as_slice());
            rx.recv().expect("warmup recv");
        }
        let mut lats = Vec::with_capacity(CYCLES);
        thread::sleep(Duration::from_millis(1));
        let t0 = Instant::now();
        for _ in 0..CYCLES {
            let t = Instant::now();
            producer.call(Opcode::RingAppend, 0, append.as_slice());
            rx.recv().expect("recv");
            lats.push(t.elapsed().as_nanos() as u64);
        }
        summarize(CYCLES, t0.elapsed(), lats)
    })
}

/// Median of a sorted slice (mean of the two middle values for an even count).
fn median(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    }
}

/// `git` HEAD of the checkout and whether the tree is dirty, so a log records its commit.
fn checkout_commit() -> String {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
    };
    match (git(&["rev-parse", "HEAD"]), git(&["status", "--porcelain"])) {
        (Some(head), Some(st)) if st.is_empty() => head,
        (Some(head), Some(_)) => format!("{head} (dirty tree)"),
        _ => "unknown (git unavailable)".into(),
    }
}

fn row(label: &str, unit: &str, proto: Proto, r: Res) {
    println!(
        "  {label:<38} {:<14} {:>12.0} {unit:<7} p50={:>8.1}us p99={:>9.1}us",
        proto.name(),
        r.rate,
        r.p50_us,
        r.p99_us
    );
}

fn rvdt_vs_rvrp_same_run() {
    const DURABLE: &[Proto] = &[Proto::Rvdt, Proto::Rvrp, Proto::RvrpWorker];
    const LONG_POLL: &[Proto] = &[
        Proto::Rvdt,
        Proto::Rvrp,
        Proto::RvrpWorkerFetch,
        Proto::RvrpInlineFetch,
    ];
    const BOTH: &[Proto] = &[Proto::Rvdt, Proto::Rvrp];
    // (label, unit, workload, variants; RVDT first)
    type Case = (
        &'static str,
        &'static str,
        fn(Proto) -> Res,
        &'static [Proto],
    );
    let cases: &[Case] = &[
        ("DictGet 64B 16c B=64 mem", "keys/s", dict_get_batch, BOTH),
        ("DictGet 64B 1c P=1 mem", "ops/s", dict_get_single, BOTH),
        (
            "RingAppend 64B 1c B=1024 pipe=8 mem",
            "msgs/s",
            ring_append_pipe,
            BOTH,
        ),
        (
            "CounterAdd 16c P=16 fdatasync",
            "ops/s",
            |p| counter_add_durable(p, 16, 16, 60),
            DURABLE,
        ),
        (
            "CounterAdd 16c P=1 fdatasync",
            "ops/s",
            |p| counter_add_durable(p, 16, 1, 200),
            DURABLE,
        ),
        (
            "RingFetch long-poll wake 1c",
            "wakes/s",
            ring_fetch_longpoll,
            LONG_POLL,
        ),
    ];
    let only = env::var("RVRP_BENCH_CASE").unwrap_or_default();
    let trials = env::var("RVRP_BENCH_TRIALS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(TRIALS);
    let selected: Vec<&Case> = cases
        .iter()
        .filter(|c| c.0.contains(only.as_str()))
        .collect();
    let mut rates = vec![Vec::<[f64; PROTOS]>::new(); selected.len()];
    println!("=== rvisor-infra-data: RVDT v2 DataServer vs RVRP v2 RvrpServer (same run) ===");
    println!("commit: {}", checkout_commit());
    for trial in 0..trials {
        println!("--- trial {}/{trials} ---", trial + 1);
        for (i, (label, unit, f, variants)) in selected.iter().enumerate() {
            let mut order = variants.to_vec();
            order.rotate_left(trial % variants.len());
            let mut rate = [f64::NAN; PROTOS];
            for proto in order {
                let r = f(proto);
                row(label, unit, proto, r);
                rate[proto as usize] = r.rate;
            }
            rates[i].push(rate);
        }
    }
    println!(
        "--- summary over {trials} trials: min-max rate; ratio = variant/RVDT within each trial; \
         ahead = trials where the variant beat RVDT ---"
    );
    for ((label, unit, _, variants), trials) in selected.iter().zip(&rates) {
        for &proto in *variants {
            let k = proto as usize;
            let lo = trials.iter().map(|t| t[k]).fold(f64::MAX, f64::min);
            let hi = trials.iter().map(|t| t[k]).fold(0.0, f64::max);
            let mut ratios: Vec<f64> = trials.iter().map(|t| t[k] / t[0]).collect();
            ratios.sort_by(f64::total_cmp);
            let ratio = if proto == Proto::Rvdt {
                String::new()
            } else {
                format!(
                    "ratio {:.2}-{:.2} (median {:.2}) ahead {}/{}",
                    ratios[0],
                    ratios[ratios.len() - 1],
                    median(&ratios),
                    ratios.iter().filter(|&&r| r > 1.0).count(),
                    ratios.len()
                )
            };
            println!(
                "  {label:<38} {:<14} {lo:>11.0}-{hi:<11.0} {unit:<7} {ratio}",
                proto.name()
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Open Decision 4: 64 / 256 / 1024 connection scaling + RSS/Threads
// ---------------------------------------------------------------------------

/// Read soft `Max open files` (`RLIMIT_NOFILE`) from `/proc/self/limits`.
fn soft_nofile_limit() -> Option<usize> {
    let text = fs::read_to_string("/proc/self/limits").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Max open files") {
            let mut parts = rest.split_whitespace();
            let soft = parts.next()?;
            if soft == "unlimited" {
                return Some(usize::MAX);
            }
            return soft.parse().ok();
        }
    }
    None
}

/// Read `(VmRSS_kib, Threads)` from `/proc/self/status`.
fn proc_self_rss_and_threads() -> (u64, u64) {
    let Ok(text) = fs::read_to_string("/proc/self/status") else {
        return (0, 0);
    };
    let mut rss = 0u64;
    let mut threads = 0u64;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:")
            && let Some(v) = rest.split_whitespace().next()
        {
            rss = v.parse().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("Threads:")
            && let Some(v) = rest.split_whitespace().next()
        {
            threads = v.parse().unwrap_or(0);
        }
    }
    (rss, threads)
}

/// Lightweight single-FD client for high-fanout scaling (no `try_clone`, no 256 KiB buffers)
/// so 1024 concurrent clients stay within `RLIMIT_NOFILE` and add minimal client RSS.
struct FanoutClient {
    stream: TcpStream,
    proto: Proto,
    sid: u64,
    tx: Vec<u8>,
    rx: Vec<u8>,
}

impl FanoutClient {
    fn connect(addr: SocketAddr, proto: Proto) -> Self {
        let stream = TcpStream::connect(addr).expect("fanout connect");
        stream.set_nodelay(true).expect("nodelay");
        stream
            .set_read_timeout(Some(TIMEOUT))
            .expect("read timeout");
        stream
            .set_write_timeout(Some(TIMEOUT))
            .expect("write timeout");
        let mut c = Self {
            stream,
            proto,
            sid: 1,
            tx: Vec::with_capacity(256),
            rx: Vec::with_capacity(256),
        };
        if proto != Proto::Rvdt {
            let hello = HelloPayload {
                min_version: rvisor_rpc::MIN_PROTOCOL_VERSION,
                max_version: rvisor_rpc::CURRENT_PROTOCOL_VERSION,
                max_message_bytes: 16 * 1024 * 1024,
                initial_stream_window: rvisor_rpc::DEFAULT_STREAM_WINDOW,
                initial_conn_window: rvisor_rpc::DEFAULT_CONN_WINDOW,
            }
            .encode();
            let hdr = RpcHeader {
                frame_type: FRAME_HELLO,
                flags: 0,
                method_id: 0,
                stream_id: 0,
                payload_len: hello.len() as u32,
                aux: 0,
            };
            c.tx.clear();
            c.tx.extend_from_slice(&hdr.encode());
            c.tx.extend_from_slice(&hello);
            c.stream.write_all(&c.tx).expect("fanout hello write");
            let mut h = [0u8; 16];
            c.stream.read_exact(&mut h).expect("fanout hello read hdr");
            let rh = RpcHeader::decode(&h);
            assert!(rh.frame_type == FRAME_HELLO && rh.flags & FLAG_ACK != 0);
            c.rx.resize(rh.payload_len as usize, 0);
            c.stream
                .read_exact(&mut c.rx)
                .expect("fanout hello read body");
        }
        c
    }

    fn call(&mut self, op: Opcode, payload: &[u8]) -> &[u8] {
        self.tx.clear();
        if self.proto == Proto::Rvdt {
            let hdr = FrameHeader::request(op, 0, self.sid, payload.len() as u32);
            self.sid += 1;
            self.tx.extend_from_slice(&hdr.encode());
            self.tx.extend_from_slice(payload);
            self.stream.write_all(&self.tx).expect("fanout rvdt write");
            let mut h = [0u8; 24];
            self.stream
                .read_exact(&mut h)
                .expect("fanout rvdt read hdr");
            let raw = RawFrameHeader::decode(&h);
            let rh = raw.validate(true).expect("fanout rvdt validate");
            assert_eq!(rh.status, StatusCode::Ok, "fanout rvdt status");
            self.rx.resize(rh.payload_len as usize, 0);
            self.stream
                .read_exact(&mut self.rx)
                .expect("fanout rvdt read body");
            &self.rx
        } else {
            let sid = self.sid as u32;
            self.sid += 2;
            let hdr = RpcHeader {
                frame_type: FRAME_OPEN,
                flags: FLAG_HALF_CLOSE | FLAG_NO_META,
                method_id: method_id(op),
                stream_id: sid,
                payload_len: payload.len() as u32,
                aux: u32::MAX,
            };
            self.tx.extend_from_slice(&hdr.encode());
            self.tx.extend_from_slice(payload);
            self.stream.write_all(&self.tx).expect("fanout rvrp write");
            let mut h = [0u8; 16];
            self.stream
                .read_exact(&mut h)
                .expect("fanout rvrp read hdr");
            let rh = RpcHeader::decode(&h);
            self.rx.resize(rh.payload_len as usize, 0);
            self.stream
                .read_exact(&mut self.rx)
                .expect("fanout rvrp read body");
            assert!(
                rh.frame_type == FRAME_DATA && rh.flags & FLAG_END_STREAM != 0 && rh.aux == 0,
                "fanout rvrp unexpected frame type {} aux {}",
                rh.frame_type,
                rh.aux
            );
            &self.rx
        }
    }
}

#[derive(Copy, Clone)]
struct FanoutRes {
    res: Res,
    rss_before_kib: u64,
    rss_peak_kib: u64,
    rss_delta_kib: u64,
    threads_delta: u64,
}

fn run_fanout_once(proto: Proto, total_conns: usize) -> FanoutRes {
    const ACTIVE_WORKERS: usize = 16;
    const WARMUP_PER_WORKER: usize = 64;
    const SAMPLES_PER_WORKER: usize = 1024;

    let (rss_before_kib, threads_before) = proc_self_rss_and_threads();
    let server = Server::start_with_max_conns(proto, DataService::in_memory(), total_conns + 32);
    let addr = server.addr();

    // Seed one Dict with one 64B value over a short-lived setup connection.
    let get_payload = {
        let mut setup = server.connect();
        let dict = create(setup.as_mut(), ObjectKind::Dict, "fanout");
        let mut put = BinWriter::new();
        put.write_u64(dict);
        put.write_u32(1);
        put.write_bytes(b"k");
        put.write_bytes(&[0x42; 64]);
        setup.call(Opcode::DictPut, 0, put.as_slice());
        let mut get = BinWriter::new();
        get.write_u64(dict);
        get.write_u32(1);
        get.write_bytes(b"k");
        get.into_vec()
    };

    // Open all `total_conns` connections and execute 1 warmup DictGet on each so every
    // server connection thread and buffer is initialized before sampling RSS / Threads.
    let mut all_conns: Vec<FanoutClient> = Vec::with_capacity(total_conns);
    for _ in 0..total_conns {
        let mut c = FanoutClient::connect(addr, proto);
        let resp = c.call(Opcode::DictGet, &get_payload);
        assert_eq!(u32::from_le_bytes(resp[..4].try_into().unwrap()), 1);
        all_conns.push(c);
    }

    let (rss_peak_kib, threads_peak) = proc_self_rss_and_threads();
    let rss_delta_kib = rss_peak_kib.saturating_sub(rss_before_kib);
    let threads_delta = threads_peak.saturating_sub(threads_before);

    // Partition connections evenly across ACTIVE_WORKERS client threads.
    let workers = ACTIVE_WORKERS.min(total_conns);
    let per_worker = total_conns / workers;
    let mut shards: Vec<Vec<FanoutClient>> = Vec::with_capacity(workers);
    for _ in 0..workers {
        let chunk = all_conns.split_off(all_conns.len() - per_worker);
        shards.push(chunk);
    }
    // Give any remainder to the first shard.
    if !all_conns.is_empty() {
        shards[0].extend(all_conns);
    }

    let start = Barrier::new(workers + 1);
    let end = Barrier::new(workers + 1);
    let (elapsed, lats) = thread::scope(|s| {
        let handles: Vec<_> = shards
            .into_iter()
            .map(|mut conns| {
                let (start, end, get_payload) = (&start, &end, &get_payload);
                s.spawn(move || {
                    let warm = catch_unwind(AssertUnwindSafe(|| {
                        let n = conns.len();
                        for i in 0..WARMUP_PER_WORKER {
                            conns[i % n].call(Opcode::DictGet, get_payload);
                        }
                    }));
                    let mut lats = Vec::with_capacity(SAMPLES_PER_WORKER);
                    start.wait();
                    let run = warm.and_then(|()| {
                        catch_unwind(AssertUnwindSafe(|| {
                            let n = conns.len();
                            for i in 0..SAMPLES_PER_WORKER {
                                let t = Instant::now();
                                conns[i % n].call(Opcode::DictGet, get_payload);
                                lats.push(t.elapsed().as_nanos() as u64);
                            }
                        }))
                    });
                    end.wait();
                    drop(conns);
                    if let Err(e) = run {
                        resume_unwind(e);
                    }
                    lats
                })
            })
            .collect();
        start.wait();
        let t0 = Instant::now();
        end.wait();
        let elapsed = t0.elapsed();
        let lats: Vec<u64> = handles
            .into_iter()
            .flat_map(|h| h.join().expect("fanout worker"))
            .collect();
        (elapsed, lats)
    });

    drop(server);
    thread::sleep(Duration::from_millis(20));

    FanoutRes {
        res: summarize(workers * SAMPLES_PER_WORKER, elapsed, lats),
        rss_before_kib,
        rss_peak_kib,
        rss_delta_kib,
        threads_delta,
    }
}

fn rvdt_vs_rvrp_fanout_scaling() {
    let trials = env::var("RVRP_BENCH_TRIALS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3usize);
    let tiers: Vec<usize> = env::var("RVRP_FANOUT_CONNS")
        .ok()
        .map(|s| {
            s.split(',')
                .filter_map(|p| p.trim().parse().ok())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec![64, 256, 1024]);
    let soft_nofile = soft_nofile_limit().unwrap_or(1024);

    println!(
        "=== rvisor-infra-data: Open Decision 4 — High-Fanout Connection Scaling (RVDT vs RVRP) ==="
    );
    println!("commit: {}", checkout_commit());
    println!("RLIMIT_NOFILE (soft): {soft_nofile}, trials: {trials}");

    for &conns in &tiers {
        // Client uses 1 fd/conn; RVDT server uses 2 fds/conn; RVRP server uses 3 fds/conn
        // (tcp + mio epoll + eventfd waker). Require 4*conns + 256 headroom.
        let required_fds = conns * 4 + 256;
        if soft_nofile < required_fds {
            println!(
                "  SKIP {conns}c: RLIMIT_NOFILE={soft_nofile} < required {required_fds} \
                 (raise with `ulimit -n {required_fds}`)"
            );
            continue;
        }
        println!(
            "=== tier: {conns} concurrent connections (16 active workers round-robin DictGet 64B) ==="
        );
        let mut rvdt_trials = Vec::with_capacity(trials);
        let mut rvrp_trials = Vec::with_capacity(trials);
        for trial in 0..trials {
            let order = if trial % 2 == 0 {
                [Proto::Rvdt, Proto::Rvrp]
            } else {
                [Proto::Rvrp, Proto::Rvdt]
            };
            let mut rvdt_r = None;
            let mut rvrp_r = None;
            for proto in order {
                let r = run_fanout_once(proto, conns);
                println!(
                    "  trial {}/{trials} {:>4}c {:<5} {:>10.0} ops/s  p50={:>7.1}us p99={:>8.1}us  \
                     rss={:>5.1}->{:>5.1}MiB (delta {:>+5.1}MiB)  threads=+{:<4}",
                    trial + 1,
                    conns,
                    proto.name(),
                    r.res.rate,
                    r.res.p50_us,
                    r.res.p99_us,
                    r.rss_before_kib as f64 / 1024.0,
                    r.rss_peak_kib as f64 / 1024.0,
                    r.rss_delta_kib as f64 / 1024.0,
                    r.threads_delta,
                );
                if proto == Proto::Rvdt {
                    rvdt_r = Some(r);
                } else {
                    rvrp_r = Some(r);
                }
            }
            rvdt_trials.push(rvdt_r.unwrap());
            rvrp_trials.push(rvrp_r.unwrap());
        }
        let mut ratios: Vec<f64> = rvdt_trials
            .iter()
            .zip(&rvrp_trials)
            .map(|(d, r)| r.res.rate / d.res.rate)
            .collect();
        ratios.sort_by(f64::total_cmp);
        let ahead = ratios.iter().filter(|&&x| x > 1.0).count();
        let range = |xs: &[FanoutRes], f: fn(&FanoutRes) -> f64| -> (f64, f64) {
            (
                xs.iter().map(f).fold(f64::MAX, f64::min),
                xs.iter().map(f).fold(0.0, f64::max),
            )
        };
        let (d_lo, d_hi) = range(&rvdt_trials, |x| x.res.rate);
        let (r_lo, r_hi) = range(&rvrp_trials, |x| x.res.rate);
        let (dp50_lo, dp50_hi) = range(&rvdt_trials, |x| x.res.p50_us);
        let (rp50_lo, rp50_hi) = range(&rvrp_trials, |x| x.res.p50_us);
        let (drss_lo, drss_hi) = range(&rvdt_trials, |x| x.rss_delta_kib as f64 / 1024.0);
        let (rrss_lo, rrss_hi) = range(&rvrp_trials, |x| x.rss_delta_kib as f64 / 1024.0);
        let d_thr = rvdt_trials
            .iter()
            .map(|x| x.threads_delta)
            .max()
            .unwrap_or(0);
        let r_thr = rvrp_trials
            .iter()
            .map(|x| x.threads_delta)
            .max()
            .unwrap_or(0);
        println!(
            "  summary {conns}c RVDT: {d_lo:.0}-{d_hi:.0} ops/s  p50={dp50_lo:.1}-{dp50_hi:.1}us  \
             rss_delta={drss_lo:.1}-{drss_hi:.1}MiB  threads=+{d_thr}"
        );
        println!(
            "  summary {conns}c RVRP: {r_lo:.0}-{r_hi:.0} ops/s  p50={rp50_lo:.1}-{rp50_hi:.1}us  \
             rss_delta={rrss_lo:.1}-{rrss_hi:.1}MiB  threads=+{r_thr}  \
             ratio {:.2}-{:.2} (med {:.2}) ahead {ahead}/{trials}",
            ratios[0],
            ratios[ratios.len() - 1],
            median(&ratios)
        );
    }
}

// ---------------------------------------------------------------------------
// Step 7: Fine-grained long-poll RingFetch wake stage breakdown
// ---------------------------------------------------------------------------

struct StageStats {
    cycles: usize,
    parked_cycles: usize,
    send_to_append_enter: Vec<u64>,
    append_enter_to_notify: Vec<u64>,
    notify_to_fetch_woke: Vec<u64>,
    fetch_woke_to_encoded: Vec<u64>,
    encoded_to_dispatched: Vec<u64>,
    dispatched_to_cons_recv: Vec<u64>,
    notify_to_prod_recv: Vec<u64>,
    total_e2e: Vec<u64>,
}

fn pct(xs: &mut [u64], p: usize) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    xs.sort_unstable();
    xs[(xs.len() - 1) * p / 100] as f64 / 1000.0
}

fn run_longpoll_stages(proto: Proto, guaranteed_parked: bool, cycles: usize) -> StageStats {
    longpoll_probe::set_enabled(true);
    let server = Server::start(proto, DataService::in_memory());
    let ring = create(server.connect().as_mut(), ObjectKind::Ring, "lp-stages");
    let mut consumer = server.connect();
    let mut producer = server.connect();

    let mut stats_req = BinWriter::new();
    stats_req.write_u64(ring);
    let mut r = BinReader::new(producer.call(Opcode::RingStats, 0, stats_req.as_slice()));
    let _earliest = r.read_u64().expect("earliest");
    let tail = r.read_u64().expect("tail");

    let mut append = BinWriter::new();
    append.write_u64(ring);
    append.write_u32(1);
    append.write_bytes(&[7u8; 64]);

    let (tx, rx) = mpsc::channel::<(u64, u64)>();
    let (go_tx, go_rx) = mpsc::channel::<()>();

    let res = thread::scope(|s| {
        s.spawn(move || {
            let mut cursor = tail;
            for _ in 0..cycles + 100 {
                if guaranteed_parked && go_rx.recv().is_err() {
                    break;
                }
                let mut req = BinWriter::new();
                req.write_u64(ring);
                req.write_str("");
                req.write_u64(cursor);
                req.write_u32(1);
                req.write_u32(0);
                req.write_u32(5_000);
                let resp = consumer.call(Opcode::RingFetch, 0, req.as_slice());
                let cons_recv_ns = longpoll_probe::now_ns();
                let mut r = BinReader::new(resp);
                cursor = r.read_u64().expect("next_seq");
                let _tail = r.read_u64();
                assert_eq!(r.read_u32().expect("count"), 1);
                tx.send((cursor, cons_recv_ns)).expect("signal");
            }
        });

        for _ in 0..100 {
            longpoll_probe::reset_cycle();
            if guaranteed_parked {
                go_tx.send(()).unwrap();
                while longpoll_probe::fetch_parked_ns() == 0 {
                    thread::yield_now();
                }
            }
            producer.call(Opcode::RingAppend, 0, append.as_slice());
            rx.recv().expect("warmup recv");
        }

        let mut st = StageStats {
            cycles,
            parked_cycles: 0,
            send_to_append_enter: Vec::with_capacity(cycles),
            append_enter_to_notify: Vec::with_capacity(cycles),
            notify_to_fetch_woke: Vec::with_capacity(cycles),
            fetch_woke_to_encoded: Vec::with_capacity(cycles),
            encoded_to_dispatched: Vec::with_capacity(cycles),
            dispatched_to_cons_recv: Vec::with_capacity(cycles),
            notify_to_prod_recv: Vec::with_capacity(cycles),
            total_e2e: Vec::with_capacity(cycles),
        };

        for _ in 0..cycles {
            longpoll_probe::reset_cycle();
            if guaranteed_parked {
                go_tx.send(()).unwrap();
                while longpoll_probe::fetch_parked_ns() == 0 {
                    thread::yield_now();
                }
            }
            let prod_send_ns = longpoll_probe::now_ns();
            producer.call(Opcode::RingAppend, 0, append.as_slice());
            let prod_recv_ns = longpoll_probe::now_ns();
            let (_cursor, cons_recv_ns) = rx.recv().expect("recv");
            let snap = longpoll_probe::snapshot();

            st.total_e2e.push(cons_recv_ns.saturating_sub(prod_send_ns));
            if snap.append_enter_ns >= prod_send_ns {
                st.send_to_append_enter
                    .push(snap.append_enter_ns - prod_send_ns);
            }
            if snap.append_notify_ns >= snap.append_enter_ns && snap.append_enter_ns > 0 {
                st.append_enter_to_notify
                    .push(snap.append_notify_ns - snap.append_enter_ns);
            }
            if prod_recv_ns >= snap.append_notify_ns && snap.append_notify_ns > 0 {
                st.notify_to_prod_recv
                    .push(prod_recv_ns - snap.append_notify_ns);
            }
            if snap.fetch_parked_ns > 0 {
                st.parked_cycles += 1;
                if snap.fetch_woke_ns >= snap.append_notify_ns && snap.append_notify_ns > 0 {
                    st.notify_to_fetch_woke
                        .push(snap.fetch_woke_ns - snap.append_notify_ns);
                }
                if snap.fetch_encoded_ns >= snap.fetch_woke_ns && snap.fetch_woke_ns > 0 {
                    st.fetch_woke_to_encoded
                        .push(snap.fetch_encoded_ns - snap.fetch_woke_ns);
                }
            }
            if snap.reply_dispatched_ns >= snap.fetch_encoded_ns && snap.fetch_encoded_ns > 0 {
                st.encoded_to_dispatched
                    .push(snap.reply_dispatched_ns - snap.fetch_encoded_ns);
            }
            if cons_recv_ns >= snap.reply_dispatched_ns && snap.reply_dispatched_ns > 0 {
                st.dispatched_to_cons_recv
                    .push(cons_recv_ns - snap.reply_dispatched_ns);
            }
        }
        st
    });

    longpoll_probe::set_enabled(false);
    res
}

fn print_stage_stats(mode: &str, proto: Proto, st: &mut StageStats) {
    println!(
        "  [{mode:<11}] {:<14} parked={:>4}/{}  total p50={:>6.1}us p99={:>7.1}us",
        proto.name(),
        st.parked_cycles,
        st.cycles,
        pct(&mut st.total_e2e, 50),
        pct(&mut st.total_e2e, 99),
    );
    println!(
        "      send->app_in={:>5.1}/{:>6.1}  app_in->notify={:>4.1}/{:>5.1}  \
         notify->woke={:>5.1}/{:>6.1}  woke->enc={:>4.1}/{:>5.1}  \
         enc->disp={:>5.1}/{:>6.1}  disp->recv={:>5.1}/{:>6.1}  \
         (notify->prod_recv={:>5.1}/{:>6.1}) [p50/p99 us]",
        pct(&mut st.send_to_append_enter, 50),
        pct(&mut st.send_to_append_enter, 99),
        pct(&mut st.append_enter_to_notify, 50),
        pct(&mut st.append_enter_to_notify, 99),
        pct(&mut st.notify_to_fetch_woke, 50),
        pct(&mut st.notify_to_fetch_woke, 99),
        pct(&mut st.fetch_woke_to_encoded, 50),
        pct(&mut st.fetch_woke_to_encoded, 99),
        pct(&mut st.encoded_to_dispatched, 50),
        pct(&mut st.encoded_to_dispatched, 99),
        pct(&mut st.dispatched_to_cons_recv, 50),
        pct(&mut st.dispatched_to_cons_recv, 99),
        pct(&mut st.notify_to_prod_recv, 50),
        pct(&mut st.notify_to_prod_recv, 99),
    );
}

fn rvdt_vs_rvrp_longpoll_stages() {
    const CYCLES: usize = 1_500;
    println!("=== rvisor-infra-data: Step 7 — Long-Poll RingFetch Wake Stage Breakdown ===");
    println!("commit: {}", checkout_commit());
    for (mode, guaranteed_parked) in [("parked-sync", true), ("racing", false)] {
        println!("--- mode: {mode} ({CYCLES} cycles) ---");
        for proto in [
            Proto::Rvdt,
            Proto::Rvrp,
            Proto::RvrpWorkerFetch,
            Proto::RvrpInlineFetch,
        ] {
            let mut st = run_longpoll_stages(proto, guaranteed_parked, CYCLES);
            print_stage_stats(mode, proto, &mut st);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--bench")
        .collect();
    match args.as_slice() {
        [] => {
            rvdt_vs_rvrp_same_run();
            rvdt_vs_rvrp_fanout_scaling();
            rvdt_vs_rvrp_longpoll_stages();
        }
        [case] if case == "rvdt_vs_rvrp_same_run" => rvdt_vs_rvrp_same_run(),
        [case] if case == "rvdt_vs_rvrp_fanout_scaling" => rvdt_vs_rvrp_fanout_scaling(),
        [case] if case == "rvdt_vs_rvrp_longpoll_stages" => rvdt_vs_rvrp_longpoll_stages(),
        _ => {
            eprintln!(
                "unknown rvrp bench argument: {}\nvalid cases: rvdt_vs_rvrp_same_run, rvdt_vs_rvrp_fanout_scaling, rvdt_vs_rvrp_longpoll_stages",
                args.join(" ")
            );
            std::process::exit(1);
        }
    }
}
