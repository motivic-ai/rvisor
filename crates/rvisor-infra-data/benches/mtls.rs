#![forbid(unsafe_code)]

//! Plaintext TCP vs mTLS 1.3 (`rvisor-infra-svid`) benchmark for `rvisor-infra-data`.
//!
//! Run explicitly in optimised (`bench`) mode:
//! ```sh
//! cargo bench -p rvisor-infra-data --bench mtls
//! ```

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ServerConfig};
use rvisor_infra_data::{
    BinWriter, BoundAddress, CreateOrOpenReq, DataClient, DataError, DataServer, DataServerHandle,
    DataService, ListenEndpoint, ObjectKind, Opcode,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, PeerPolicy,
    RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TwoLoopAuthority, build_mtls_client_config,
    build_mtls_server_config, now_unix_secs,
};

const TRUST_DOMAIN: &str = "rvisor.bench";
const DEFAULT_TRIALS: usize = 3;
const WARMUP: Duration = Duration::from_millis(150);
const MEASURE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum TransportMode {
    Plain,
    Mtls,
}

impl TransportMode {
    fn label(self) -> &'static str {
        match self {
            Self::Plain => "Plain",
            Self::Mtls => "mTLS1.3",
        }
    }
}

struct MtlsFixture {
    server_cfg: Arc<ServerConfig>,
    client_cfg: Arc<ClientConfig>,
}

impl MtlsFixture {
    fn new() -> Self {
        let now = now_unix_secs();
        let authority = TwoLoopAuthority::new(
            TRUST_DOMAIN,
            now,
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("TwoLoopAuthority");
        let srv_id =
            SvidId::from_role(TRUST_DOMAIN, &SvidRole::log("us-west", "data", "bench-1")).unwrap();
        let cli_id =
            SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker("us-west", "bench-cli")).unwrap();
        let srv_leaf = authority
            .issue_leaf(&srv_id, now, DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let cli_leaf = authority
            .issue_leaf(&cli_id, now, DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let srv_res = Arc::new(RotatingSvidStore::new(&srv_leaf).unwrap());
        let cli_res = Arc::new(RotatingSvidStore::new(&cli_leaf).unwrap());
        let server_cfg = build_mtls_server_config(
            srv_res,
            authority.trust_bundle_store(),
            PeerPolicy::roles_in_region(TRUST_DOMAIN, "us-west", [SvidRoleKind::Worker]),
        )
        .unwrap();
        let client_cfg = build_mtls_client_config(
            cli_res,
            authority.trust_bundle_store(),
            PeerPolicy::roles_in_region(TRUST_DOMAIN, "us-west", [SvidRoleKind::Log]),
        )
        .unwrap();
        Self {
            server_cfg,
            client_cfg,
        }
    }
}

fn tcp_addr(bound: &BoundAddress) -> SocketAddr {
    match bound {
        BoundAddress::Tcp(sa) => *sa,
        #[cfg(unix)]
        BoundAddress::Unix(p) => panic!("expected TCP, got {}", p.display()),
    }
}

fn spawn_server(
    mode: TransportMode,
    fixture: &MtlsFixture,
    max_conns: usize,
) -> (DataServerHandle, SocketAddr) {
    let svc = Arc::new(DataService::in_memory());
    let server = match mode {
        TransportMode::Plain => {
            DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc).expect("bind plain")
        }
        TransportMode::Mtls => {
            DataServer::bind_tcp_tls("127.0.0.1:0", svc, Arc::clone(&fixture.server_cfg))
                .expect("bind tls")
        }
    }
    .with_max_connections(max_conns);
    let handle = server.spawn();
    let addr = tcp_addr(handle.bound_addr());
    (handle, addr)
}

fn connect_client(mode: TransportMode, addr: SocketAddr, fixture: &MtlsFixture) -> DataClient {
    match mode {
        TransportMode::Plain => DataClient::connect_tcp(addr).expect("connect plain"),
        TransportMode::Mtls => {
            DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&fixture.client_cfg))
                .expect("connect tls")
        }
    }
}

fn percentile_us(sorted_ns: &[u64], pct: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = ((sorted_ns.len() - 1) as f64 * pct).round() as usize;
    sorted_ns[idx.min(sorted_ns.len() - 1)] as f64 / 1_000.0
}

fn median(vals: &[f64]) -> f64 {
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let n = s.len();
    if n == 0 {
        0.0
    } else if n % 2 == 1 {
        s[n / 2]
    } else {
        (s[n / 2 - 1] + s[n / 2]) / 2.0
    }
}

fn proc_rss_kib_and_threads() -> (u64, usize) {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return (0, 0);
    };
    let mut rss = 0u64;
    let mut threads = 0usize;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(num) = rest.split_whitespace().next() {
                rss = num.parse().unwrap_or(0);
            }
        } else if let Some(rest) = line.strip_prefix("Threads:")
            && let Some(num) = rest.split_whitespace().next()
        {
            threads = num.parse().unwrap_or(0);
        }
    }
    (rss, threads)
}

/// Opens for every worker at once. Unlike a `Barrier`, a worker that died before reaching it
/// strands nobody.
#[derive(Default)]
struct StartGate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl StartGate {
    fn wait(&self) {
        let mut open = self.open.lock().unwrap();
        while !*open {
            open = self.cv.wait(open).unwrap();
        }
    }

    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.cv.notify_all();
    }
}

/// Returns once every worker has reported its connect result, or at the first failure: a connect
/// error, or a worker that died without reporting. Workers drop their sender after reporting.
fn await_connected(rx: &mpsc::Receiver<Result<(), String>>, workers: usize) -> Result<(), String> {
    for _ in 0..workers {
        match rx.recv() {
            Ok(result) => result?,
            Err(_) => return Err("a worker thread died while connecting".into()),
        }
    }
    Ok(())
}

/// Releases the workers and returns the measured interval in seconds. After a failed connect it
/// only releases them, with `stop` already set so none sends a request.
fn open_and_measure(
    connected: &Result<(), String>,
    gate: &StartGate,
    measuring: &AtomicBool,
    stop: &AtomicBool,
) -> f64 {
    if connected.is_err() {
        stop.store(true, Ordering::Release);
        gate.open();
        return 0.0;
    }
    gate.open();
    thread::sleep(WARMUP);
    let t_start = Instant::now();
    measuring.store(true, Ordering::Release);
    thread::sleep(MEASURE);
    stop.store(true, Ordering::Release);
    t_start.elapsed().as_secs_f64()
}

/// Joins every worker and stops the server, then reports a connect failure or a worker's panic.
fn finish_workers<T>(
    joins: Vec<thread::JoinHandle<Option<T>>>,
    handle: DataServerHandle,
    connected: Result<(), String>,
    what: &str,
) -> Vec<T> {
    let joined: Vec<_> = joins.into_iter().map(thread::JoinHandle::join).collect();
    handle.shutdown();
    if let Err(err) = connected {
        panic!("{what}: a client failed to connect ({err})");
    }
    joined
        .into_iter()
        .map(|j| match j {
            Ok(sample) => sample.expect("every worker connected"),
            Err(panic) => std::panic::resume_unwind(panic),
        })
        .collect()
}

fn trials_from_env() -> usize {
    std::env::var("MTLS_BENCH_TRIALS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(DEFAULT_TRIALS)
}

struct WorkloadSample {
    rate: f64,
    p50_us: f64,
    p99_us: f64,
}

fn run_dict_get_case(
    mode: TransportMode,
    fixture: &MtlsFixture,
    clients: usize,
    pipeline: usize,
) -> WorkloadSample {
    let (handle, addr) = spawn_server(mode, fixture, clients.max(64));
    let mut setup = connect_client(mode, addr, fixture);
    let dict = setup
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "bench", "d1"))
        .unwrap();
    let val = vec![b'x'; 64];
    let mut kvs: Vec<(String, &[u8])> = Vec::with_capacity(64);
    for i in 0..64 {
        kvs.push((format!("k{i:04}"), val.as_slice()));
    }
    let pairs: Vec<(&str, &[u8])> = kvs.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    setup.dict_put(dict.object_id, &pairs, false).unwrap();
    drop(setup);

    let mut payload_buf = BinWriter::with_capacity(64);
    payload_buf.write_u64(dict.object_id);
    payload_buf.write_u32(1);
    payload_buf.write_bytes(b"k0007");
    let req_payload = Arc::new(payload_buf.as_slice().to_vec());

    let gate = Arc::new(StartGate::default());
    let (connected_tx, connected_rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let measuring = Arc::new(AtomicBool::new(false));
    let mut joins = Vec::with_capacity(clients);

    for _ in 0..clients {
        let gate = Arc::clone(&gate);
        let tx = connected_tx.clone();
        let st = Arc::clone(&stop);
        let ms = Arc::clone(&measuring);
        let pl = Arc::clone(&req_payload);
        let ccfg = Arc::clone(&fixture.client_cfg);
        joins.push(thread::spawn(move || {
            let connected = match mode {
                TransportMode::Plain => DataClient::connect_tcp(addr),
                TransportMode::Mtls => DataClient::connect_tcp_tls_default_name(addr, ccfg),
            };
            let _ = tx.send(connected.as_ref().map(|_| ()).map_err(ToString::to_string));
            drop(tx);
            let mut ops = 0u64;
            let mut lats = Vec::with_capacity(16_384);
            gate.wait();
            let mut c = connected.ok()?;
            while !st.load(Ordering::Relaxed) {
                let rec = ms.load(Ordering::Relaxed);
                let t0 = if rec { Some(Instant::now()) } else { None };
                for _ in 0..pipeline {
                    c.send_pipelined(Opcode::DictGet, 0, &pl).unwrap();
                }
                c.flush().unwrap();
                for _ in 0..pipeline {
                    let _ = c.recv_raw().unwrap();
                }
                if let Some(t0) = t0 {
                    ops += pipeline as u64;
                    if lats.len() < 32_768 {
                        lats.push(t0.elapsed().as_nanos() as u64);
                    }
                }
            }
            Some((ops, lats))
        }));
    }
    drop(connected_tx);

    let connected = await_connected(&connected_rx, clients);
    let elapsed = open_and_measure(&connected, &gate, &measuring, &stop);

    let mut total_ops = 0u64;
    let mut all_lats = Vec::new();
    let what = format!("{clients} {} clients", mode.label());
    for (o, mut l) in finish_workers(joins, handle, connected, &what) {
        total_ops += o;
        all_lats.append(&mut l);
    }
    all_lats.sort_unstable();
    WorkloadSample {
        rate: total_ops as f64 / elapsed,
        p50_us: percentile_us(&all_lats, 0.50),
        p99_us: percentile_us(&all_lats, 0.99),
    }
}

fn run_counter_add_case(
    mode: TransportMode,
    fixture: &MtlsFixture,
    clients: usize,
    pipeline: usize,
) -> WorkloadSample {
    let (handle, addr) = spawn_server(mode, fixture, clients.max(64));
    let mut setup = connect_client(mode, addr, fixture);
    let cnt = setup
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "bench", "c1"))
        .unwrap();
    drop(setup);

    let mut payload_buf = BinWriter::with_capacity(16);
    payload_buf.write_u64(cnt.object_id);
    payload_buf.write_i64(1);
    let req_payload = Arc::new(payload_buf.as_slice().to_vec());

    let gate = Arc::new(StartGate::default());
    let (connected_tx, connected_rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let measuring = Arc::new(AtomicBool::new(false));
    let mut joins = Vec::with_capacity(clients);

    for _ in 0..clients {
        let gate = Arc::clone(&gate);
        let tx = connected_tx.clone();
        let st = Arc::clone(&stop);
        let ms = Arc::clone(&measuring);
        let pl = Arc::clone(&req_payload);
        let ccfg = Arc::clone(&fixture.client_cfg);
        joins.push(thread::spawn(move || {
            let connected = match mode {
                TransportMode::Plain => DataClient::connect_tcp(addr),
                TransportMode::Mtls => DataClient::connect_tcp_tls_default_name(addr, ccfg),
            };
            let _ = tx.send(connected.as_ref().map(|_| ()).map_err(ToString::to_string));
            drop(tx);
            let mut ops = 0u64;
            let mut lats = Vec::with_capacity(16_384);
            gate.wait();
            let mut c = connected.ok()?;
            while !st.load(Ordering::Relaxed) {
                let rec = ms.load(Ordering::Relaxed);
                let t0 = if rec { Some(Instant::now()) } else { None };
                for _ in 0..pipeline {
                    c.send_pipelined(Opcode::CounterAdd, 0, &pl).unwrap();
                }
                c.flush().unwrap();
                for _ in 0..pipeline {
                    let _ = c.recv_raw().unwrap();
                }
                if let Some(t0) = t0 {
                    ops += pipeline as u64;
                    if lats.len() < 32_768 {
                        lats.push(t0.elapsed().as_nanos() as u64);
                    }
                }
            }
            Some((ops, lats))
        }));
    }
    drop(connected_tx);

    let connected = await_connected(&connected_rx, clients);
    let elapsed = open_and_measure(&connected, &gate, &measuring, &stop);

    let mut total_ops = 0u64;
    let mut all_lats = Vec::new();
    let what = format!("{clients} {} clients", mode.label());
    for (o, mut l) in finish_workers(joins, handle, connected, &what) {
        total_ops += o;
        all_lats.append(&mut l);
    }
    all_lats.sort_unstable();
    WorkloadSample {
        rate: total_ops as f64 / elapsed,
        p50_us: percentile_us(&all_lats, 0.50),
        p99_us: percentile_us(&all_lats, 0.99),
    }
}

fn run_ring_append_case(mode: TransportMode, fixture: &MtlsFixture) -> WorkloadSample {
    let (handle, addr) = spawn_server(mode, fixture, 64);
    let mut client = connect_client(mode, addr, fixture);
    let ring = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "bench", "r1"))
        .unwrap();
    let msg = vec![b'a'; 1024];
    let batch: Vec<&[u8]> = vec![msg.as_slice(); 64];

    let warm_end = Instant::now() + WARMUP;
    while Instant::now() < warm_end {
        client
            .ring_append_batch(ring.object_id, &batch, false)
            .unwrap();
    }

    let t_start = Instant::now();
    let measure_end = t_start + MEASURE;
    let mut msgs = 0u64;
    let mut lats = Vec::with_capacity(16_384);
    while Instant::now() < measure_end {
        let t0 = Instant::now();
        client
            .ring_append_batch(ring.object_id, &batch, false)
            .unwrap();
        msgs += batch.len() as u64;
        if lats.len() < 32_768 {
            lats.push(t0.elapsed().as_nanos() as u64);
        }
    }
    let elapsed = t_start.elapsed().as_secs_f64();
    drop(client);
    handle.shutdown();
    lats.sort_unstable();
    WorkloadSample {
        rate: msgs as f64 / elapsed,
        p50_us: percentile_us(&lats, 0.50),
        p99_us: percentile_us(&lats, 0.99),
    }
}

fn mtls_vs_plaintext_workloads() {
    let trials = trials_from_env();
    let fixture = MtlsFixture::new();

    println!("=== rvisor-infra-data: Plaintext TCP vs mTLS 1.3 (rvisor-infra-svid) Workloads ===");
    println!(
        "trials: {trials}, warmup: {:?}, measure: {:?}",
        WARMUP, MEASURE
    );

    let cases: &[(&str, &str)] = &[
        ("DictGet 64B 1c P=1 mem", "ops/s"),
        ("DictGet 64B 1c P=16 mem", "ops/s"),
        ("DictGet 64B 16c P=1 mem", "ops/s"),
        ("DictGet 64B 16c P=16 mem", "ops/s"),
        ("CounterAdd 16c P=16 mem", "ops/s"),
        ("RingAppend 1024B 1c B=64 mem", "msgs/s"),
    ];

    let mut plain_rates: Vec<Vec<f64>> = vec![Vec::new(); cases.len()];
    let mut mtls_rates: Vec<Vec<f64>> = vec![Vec::new(); cases.len()];
    let mut ratios: Vec<Vec<f64>> = vec![Vec::new(); cases.len()];

    for trial in 0..trials {
        println!("--- trial {}/{trials} ---", trial + 1);
        let order = if trial % 2 == 0 {
            [TransportMode::Plain, TransportMode::Mtls]
        } else {
            [TransportMode::Mtls, TransportMode::Plain]
        };

        for (ci, &(name, unit)) in cases.iter().enumerate() {
            let mut p_sample = None;
            let mut m_sample = None;
            for mode in order {
                let s = match ci {
                    0 => run_dict_get_case(mode, &fixture, 1, 1),
                    1 => run_dict_get_case(mode, &fixture, 1, 16),
                    2 => run_dict_get_case(mode, &fixture, 16, 1),
                    3 => run_dict_get_case(mode, &fixture, 16, 16),
                    4 => run_counter_add_case(mode, &fixture, 16, 16),
                    5 => run_ring_append_case(mode, &fixture),
                    _ => unreachable!(),
                };
                println!(
                    "  {:<30} {:<8} {:>12.0} {:<6} p50={:>8.1}us p99={:>8.1}us",
                    name,
                    mode.label(),
                    s.rate,
                    unit,
                    s.p50_us,
                    s.p99_us
                );
                match mode {
                    TransportMode::Plain => p_sample = Some(s),
                    TransportMode::Mtls => m_sample = Some(s),
                }
            }
            let pr = p_sample.unwrap().rate;
            let mr = m_sample.unwrap().rate;
            plain_rates[ci].push(pr);
            mtls_rates[ci].push(mr);
            ratios[ci].push(mr / pr);
        }
    }

    println!("--- summary over {trials} trials: min-max rate; ratio = mTLS1.3 / Plain ---");
    for (ci, &(name, unit)) in cases.iter().enumerate() {
        let pmin = plain_rates[ci]
            .iter()
            .copied()
            .fold(f64::INFINITY, f64::min);
        let pmax = plain_rates[ci]
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let mmin = mtls_rates[ci].iter().copied().fold(f64::INFINITY, f64::min);
        let mmax = mtls_rates[ci]
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let rmin = ratios[ci].iter().copied().fold(f64::INFINITY, f64::min);
        let rmax = ratios[ci].iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let rmed = median(&ratios[ci]);
        println!(
            "  {:<30} Plain {:>9.0}-{:<9.0} {:<6} | mTLS {:>9.0}-{:<9.0} | ratio {:.2}-{:.2} (med {:.2})",
            name, pmin, pmax, unit, mmin, mmax, rmin, rmax, rmed
        );
    }
}

struct ScalingSample {
    ops_per_sec: f64,
    p50_us: f64,
    p99_us: f64,
    hs_wall_ms: f64,
    hs_p50_us: f64,
    hs_p99_us: f64,
    rss_before_mib: f64,
    rss_peak_mib: f64,
    threads_delta: isize,
}

fn run_scaling_tier(
    mode: TransportMode,
    fixture: &MtlsFixture,
    total_conns: usize,
) -> ScalingSample {
    const WORKERS: usize = 16;
    assert_eq!(total_conns % WORKERS, 0);
    let conns_per_worker = total_conns / WORKERS;

    let (rss_before, threads_before) = proc_rss_kib_and_threads();
    let (handle, addr) = spawn_server(mode, fixture, total_conns + 16);

    let mut setup = connect_client(mode, addr, fixture);
    let dict = setup
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "scale", "d1"))
        .unwrap();
    let val = vec![b'z'; 64];
    setup
        .dict_put(dict.object_id, &[("k0", val.as_slice())], false)
        .unwrap();
    drop(setup);

    let mut payload_buf = BinWriter::with_capacity(32);
    payload_buf.write_u64(dict.object_id);
    payload_buf.write_u32(1);
    payload_buf.write_bytes(b"k0");
    let req_payload = Arc::new(payload_buf.as_slice().to_vec());

    let gate = Arc::new(StartGate::default());
    let (connected_tx, connected_rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let measuring = Arc::new(AtomicBool::new(false));
    let mut joins = Vec::with_capacity(WORKERS);

    let hs_wall_start = Instant::now();
    for _ in 0..WORKERS {
        let gate = Arc::clone(&gate);
        let tx = connected_tx.clone();
        let st = Arc::clone(&stop);
        let ms = Arc::clone(&measuring);
        let pl = Arc::clone(&req_payload);
        let ccfg = Arc::clone(&fixture.client_cfg);
        joins.push(thread::spawn(move || {
            let connected = (|| -> Result<_, DataError> {
                let mut conns = Vec::with_capacity(conns_per_worker);
                let mut hs_lats = Vec::with_capacity(conns_per_worker);
                for _ in 0..conns_per_worker {
                    let t0 = Instant::now();
                    let mut c = match mode {
                        TransportMode::Plain => DataClient::connect_tcp(addr)?,
                        TransportMode::Mtls => {
                            DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&ccfg))?
                        }
                    };
                    // Force full server-side TLS 1.3 handshake completion before recording handshake latency.
                    c.ping(1)?;
                    hs_lats.push(t0.elapsed().as_nanos() as u64);
                    conns.push(c);
                }
                Ok((conns, hs_lats))
            })();
            let _ = tx.send(connected.as_ref().map(|_| ()).map_err(ToString::to_string));
            drop(tx);
            gate.wait();
            let (mut conns, hs_lats) = connected.ok()?;

            let mut ops = 0u64;
            let mut op_lats = Vec::with_capacity(8192);
            let mut idx = 0usize;
            let len = conns.len();
            while !st.load(Ordering::Relaxed) {
                let rec = ms.load(Ordering::Relaxed);
                let cur = idx;
                idx = (idx + 1) % len;
                let c = &mut conns[cur];
                let t0 = if rec { Some(Instant::now()) } else { None };
                c.send_pipelined(Opcode::DictGet, 0, &pl).unwrap();
                c.flush().unwrap();
                let _ = c.recv_raw().unwrap();
                if let Some(t0) = t0 {
                    ops += 1;
                    if op_lats.len() < 16_384 {
                        op_lats.push(t0.elapsed().as_nanos() as u64);
                    }
                }
            }
            drop(conns);
            Some((ops, op_lats, hs_lats))
        }));
    }
    drop(connected_tx);

    let connected = await_connected(&connected_rx, WORKERS);
    let hs_wall_ms = hs_wall_start.elapsed().as_secs_f64() * 1_000.0;
    let (rss_peak, threads_peak) = proc_rss_kib_and_threads();

    let elapsed = open_and_measure(&connected, &gate, &measuring, &stop);

    let mut total_ops = 0u64;
    let mut all_op_lats = Vec::new();
    let mut all_hs_lats = Vec::new();
    let what = format!(
        "{total_conns} {} connections (about {} file descriptors in one process, see `ulimit -n`)",
        mode.label(),
        scaling_fds(total_conns)
    );
    for (o, mut ol, mut hl) in finish_workers(joins, handle, connected, &what) {
        total_ops += o;
        all_op_lats.append(&mut ol);
        all_hs_lats.append(&mut hl);
    }

    all_op_lats.sort_unstable();
    all_hs_lats.sort_unstable();
    ScalingSample {
        ops_per_sec: total_ops as f64 / elapsed,
        p50_us: percentile_us(&all_op_lats, 0.50),
        p99_us: percentile_us(&all_op_lats, 0.99),
        hs_wall_ms,
        hs_p50_us: percentile_us(&all_hs_lats, 0.50),
        hs_p99_us: percentile_us(&all_hs_lats, 0.99),
        rss_before_mib: rss_before as f64 / 1024.0,
        rss_peak_mib: rss_peak as f64 / 1024.0,
        threads_delta: threads_peak as isize - threads_before as isize,
    }
}

const SCALING_TIERS: [usize; 3] = [64, 256, 1024];

/// File descriptors one tier needs in this process: both ends of every connection, and slack.
fn scaling_fds(conns: usize) -> usize {
    2 * conns + 64
}

fn soft_nofile_limit() -> Option<usize> {
    let text = std::fs::read_to_string("/proc/self/limits").ok()?;
    let soft = text
        .lines()
        .find_map(|line| line.strip_prefix("Max open files"))?
        .split_whitespace()
        .next()?;
    if soft == "unlimited" {
        return Some(usize::MAX);
    }
    soft.parse().ok()
}

fn mtls_vs_plaintext_connection_scaling() {
    let trials = trials_from_env();
    let fixture = MtlsFixture::new();

    println!(
        "=== rvisor-infra-data: Plaintext TCP vs mTLS 1.3 Connection Scaling (64 / 256 / 1024c) ==="
    );
    println!("trials: {trials}, active workers: 16 round-robin DictGet 64B");

    for &tier in &SCALING_TIERS {
        println!("=== tier: {tier} concurrent connections ===");
        let mut plain_ops = Vec::new();
        let mut mtls_ops = Vec::new();
        let mut ratios = Vec::new();
        let mut plain_hs = Vec::new();
        let mut mtls_hs = Vec::new();
        let mut plain_rss_delta = Vec::new();
        let mut mtls_rss_delta = Vec::new();

        for trial in 0..trials {
            let order = if trial % 2 == 0 {
                [TransportMode::Plain, TransportMode::Mtls]
            } else {
                [TransportMode::Mtls, TransportMode::Plain]
            };
            let mut ps = None;
            let mut ms = None;
            for mode in order {
                let s = run_scaling_tier(mode, &fixture, tier);
                let delta = s.rss_peak_mib - s.rss_before_mib;
                println!(
                    "  trial {}/{trials} {:>4}c {:<7} {:>8.0} ops/s  p50={:>6.1}us p99={:>7.1}us  conn+ping={:>6.1}ms (p50={:>6.1}us p99={:>7.1}us)  rss={:>5.1}->{:>5.1}MiB (delta {:>+6.1}MiB)  threads={:+}",
                    trial + 1,
                    tier,
                    mode.label(),
                    s.ops_per_sec,
                    s.p50_us,
                    s.p99_us,
                    s.hs_wall_ms,
                    s.hs_p50_us,
                    s.hs_p99_us,
                    s.rss_before_mib,
                    s.rss_peak_mib,
                    delta,
                    s.threads_delta
                );
                match mode {
                    TransportMode::Plain => ps = Some(s),
                    TransportMode::Mtls => ms = Some(s),
                }
            }
            let ps = ps.unwrap();
            let ms = ms.unwrap();
            plain_ops.push(ps.ops_per_sec);
            mtls_ops.push(ms.ops_per_sec);
            ratios.push(ms.ops_per_sec / ps.ops_per_sec);
            plain_hs.push(ps.hs_p50_us);
            mtls_hs.push(ms.hs_p50_us);
            plain_rss_delta.push(ps.rss_peak_mib - ps.rss_before_mib);
            mtls_rss_delta.push(ms.rss_peak_mib - ms.rss_before_mib);
        }

        let pmin = plain_ops.iter().copied().fold(f64::INFINITY, f64::min);
        let pmax = plain_ops.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let mmin = mtls_ops.iter().copied().fold(f64::INFINITY, f64::min);
        let mmax = mtls_ops.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let rmin = ratios.iter().copied().fold(f64::INFINITY, f64::min);
        let rmax = ratios.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let rmed = median(&ratios);
        let phs_min = plain_hs.iter().copied().fold(f64::INFINITY, f64::min);
        let phs_max = plain_hs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let mhs_min = mtls_hs.iter().copied().fold(f64::INFINITY, f64::min);
        let mhs_max = mtls_hs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let prss_min = plain_rss_delta
            .iter()
            .copied()
            .fold(f64::INFINITY, f64::min);
        let prss_max = plain_rss_delta
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let mrss_min = mtls_rss_delta.iter().copied().fold(f64::INFINITY, f64::min);
        let mrss_max = mtls_rss_delta
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        println!(
            "  summary {tier}c Plain: {:.0}-{:.0} ops/s  hs_p50={:.1}-{:.1}us  rss_delta={:+.1}..{:+.1}MiB",
            pmin, pmax, phs_min, phs_max, prss_min, prss_max
        );
        println!(
            "  summary {tier}c mTLS : {:.0}-{:.0} ops/s  hs_p50={:.1}-{:.1}us  rss_delta={:+.1}..{:+.1}MiB  ratio {:.2}-{:.2} (med {:.2})",
            mmin, mmax, mhs_min, mhs_max, mrss_min, mrss_max, rmin, rmax, rmed
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--bench")
        .collect();
    match args.as_slice() {
        [] => {
            mtls_vs_plaintext_workloads();
            let required = scaling_fds(SCALING_TIERS[SCALING_TIERS.len() - 1]);
            match soft_nofile_limit() {
                Some(limit) if limit < required => println!(
                    "SKIP mtls_vs_plaintext_connection_scaling: RLIMIT_NOFILE={limit} < required {required} (raise with `ulimit -n 4096`)"
                ),
                _ => mtls_vs_plaintext_connection_scaling(),
            }
        }
        [case] if case == "mtls_vs_plaintext_workloads" => mtls_vs_plaintext_workloads(),
        [case] if case == "mtls_vs_plaintext_connection_scaling" => {
            mtls_vs_plaintext_connection_scaling();
        }
        _ => {
            eprintln!(
                "unknown mtls bench argument: {}\nvalid cases: mtls_vs_plaintext_workloads, mtls_vs_plaintext_connection_scaling",
                args.join(" ")
            );
            std::process::exit(1);
        }
    }
}
