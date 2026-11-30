#![forbid(unsafe_code)]

//! Same-run comparison of the data service over its own `RVDT` v1 server and over
//! `rvisor_rpc::RvrpServer` (`RVRP` v2) for the hot operations.
//!
//! Both servers run in this process over identical fresh `DataService`s; both clients are the
//! same shape (blocking socket, `BufWriter` pipelining, one reused receive buffer), so the
//! difference is the server runtime and framing.
//!
//! ```sh
//! cargo test --release -p rvisor-infra-data --test rvrp_bench -- --ignored --nocapture --test-threads=1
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
use rvisor_infra_data::proto::{BinReader, BinWriter, read_raw_frame, write_frame};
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
    /// `RVRP` with `RingFetch` run inline on the event loop, long-poll wait included.
    RvrpInlineFetch,
}

const PROTOS: usize = 4;

impl Proto {
    fn name(self) -> &'static str {
        match self {
            Self::Rvdt => "RVDT",
            Self::Rvrp => "RVRP",
            Self::RvrpWorker => "RVRP-worker",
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
        let svc = Arc::new(service);
        let ep = ListenEndpoint::Tcp("127.0.0.1:0".into());
        match proto {
            Proto::Rvdt => Self::Rvdt(DataServer::bind(ep, svc).expect("bind rvdt").spawn()),
            Proto::Rvrp | Proto::RvrpWorker | Proto::RvrpInlineFetch => {
                let handler = DataRpcHandler::new(svc)
                    .durable_on_worker(proto == Proto::RvrpWorker)
                    .inline_ring_fetch(proto == Proto::RvrpInlineFetch);
                Self::Rvrp(DataRpcServer::start(ep, handler, 1024).expect("bind rvrp"))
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

#[test]
#[ignore = "benchmark: run with --release --ignored --nocapture"]
fn rvdt_vs_rvrp_same_run() {
    const DURABLE: &[Proto] = &[Proto::Rvdt, Proto::Rvrp, Proto::RvrpWorker];
    const LONG_POLL: &[Proto] = &[Proto::Rvdt, Proto::Rvrp, Proto::RvrpInlineFetch];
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
    println!("=== rvisor-infra-data: RVDT v1 DataServer vs RVRP v2 RvrpServer (same run) ===");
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
