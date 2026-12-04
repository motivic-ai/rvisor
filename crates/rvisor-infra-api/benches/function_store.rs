#![forbid(unsafe_code)]

//! Committed reproducible `--release` benchmark comparing function-store backings:
//! - `memory` (`MemoryFunctionBacking`, in-process default)
//! - `data-1node` (single-node `rvisor-infra-data` with `fdatasync` WAL on loopback TCP)
//! - `data-3node-raft` (three-node `rvisor-infra-data` Raft group with `fdatasync` WAL on loopback TCP)
//!
//! Measures end-to-end HTTP/1.1 keep-alive latency (p50, p95, p99, mean) over 1,000 operations
//! (after 100 warmup ops) for:
//! - `PATCH /v1/functions/<name>` (read + encode + 1 durable CAS write)
//! - `POST /v1/internal/functions/scale` no-op (fresh linearizable read + log check, no CAS write)
//! - `POST /v1/internal/functions/scale` `1 -> 2` (2 durable CAS writes: persist `pending_slots`
//!   intent, create job on log, record tracked replica)
//! - `POST /v1/internal/functions/scale` `2 -> 1` (2 durable CAS writes: mark victim `stopping`,
//!   terminate job on log, record `terminate_delivered`)
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-infra-api --bench function_store
//! ```

use std::collections::HashMap;
use std::fs;
use std::hint::black_box;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_api::{ApiBackend, ApiConfig, ApiServer};
use rvisor_infra_data::{
    DataRaftStateMachine, DataServer, DataServerHandle, DataService, DataServiceConfig,
    DurabilityMode, ListenEndpoint, LocalWalDataLog, RaftDataLog, SystemClock,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{JobState, LogServer, ReadyReport, ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, FrameHeader, HostArch, LeaderTerm, LeaseTerm, PlacementEpoch,
    PlacementRecord, RECORD_VERSION, TerminateResponse, TerminateStatus, WorkerMessage,
};

const ADMIN_KEY: &str = "bench-fn-store-admin-key";
const BENCH_WORKER_ID: u64 = 42;
const SPEC_DIGEST: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const WARMUP_OPS: usize = 100;
const MEASURED_OPS: usize = 1_000;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-api-fn-store-bench-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create bench temp dir");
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

struct SingleNodeData {
    _dir: TempDirGuard,
    handle: Option<DataServerHandle>,
    addr: String,
}

impl SingleNodeData {
    fn start() -> Self {
        let dir = TempDirGuard::new("data-1node");
        let wal = Arc::new(
            LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit)
                .expect("open 1-node WAL"),
        );
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                wal,
                Arc::new(MemoryStore::new()),
                Arc::new(SystemClock::new()),
            )
            .expect("open 1-node DataService"),
        );
        let handle = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
            .expect("bind 1-node DataServer")
            .spawn();
        let addr = handle.bound_addr().to_string();
        Self {
            _dir: dir,
            handle: Some(handle),
            addr,
        }
    }
}

impl Drop for SingleNodeData {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            h.shutdown();
        }
    }
}

struct ThreeNodeRaftData {
    _dir: TempDirGuard,
    servers: Vec<DataServerHandle>,
    rafts: Vec<Arc<RaftNode<DataRaftStateMachine>>>,
    addrs: Vec<String>,
}

impl ThreeNodeRaftData {
    fn start() -> Self {
        let dir = TempDirGuard::new("data-3node");
        let ids: [NodeId; 3] = [1, 2, 3];
        let mut bounds = Vec::with_capacity(3);
        let mut raft_addrs = Vec::with_capacity(3);
        for &id in &ids {
            let b = BoundRaftNode::<DataRaftStateMachine>::bind_ephemeral()
                .expect("bind ephemeral raft port");
            raft_addrs.push((id, b.addr));
            bounds.push(b);
        }
        let cluster_cfg = ClusterConfig::voters_only(raft_addrs);

        let mut rafts = Vec::with_capacity(3);
        for (id, b) in ids.into_iter().zip(bounds) {
            let state_dir = dir.path().join(format!("node-{id}"));
            let mut rcfg = RaftConfig::new(
                id,
                cluster_cfg.clone(),
                WalDurability::Fdatasync,
                Some(state_dir),
            );
            rcfg.heartbeat_interval_ms = 25;
            rcfg.election_timeout_min_ms = 120;
            rcfg.election_timeout_max_ms = 240;
            let node = Arc::new(
                RaftNode::spawn(rcfg, DataRaftStateMachine::new("bench", 1), Some(b))
                    .expect("spawn RaftNode"),
            );
            rafts.push((id, node));
        }

        let mut servers = Vec::with_capacity(3);
        let mut raft_logs = Vec::with_capacity(3);
        let mut peer_addrs = HashMap::new();
        let mut addrs = Vec::with_capacity(3);

        for (id, raft) in &rafts {
            let raft_log = Arc::new(RaftDataLog::from_node(Arc::clone(raft)));
            let svc = Arc::new(
                DataService::with_raft_log(
                    DataServiceConfig {
                        region_name: "bench".into(),
                        region_id: 1,
                        ..DataServiceConfig::default()
                    },
                    Arc::clone(&raft_log),
                    Arc::new(MemoryStore::new()),
                    Arc::new(SystemClock::new()),
                )
                .expect("open Raft DataService"),
            );
            let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
                .expect("bind Raft DataServer")
                .spawn();
            let client_addr = server.bound_addr().to_string();
            peer_addrs.insert(*id, client_addr.clone());
            addrs.push(client_addr);
            raft_logs.push(raft_log);
            servers.push(server);
        }

        for rl in &raft_logs {
            for (&pid, addr) in &peer_addrs {
                rl.set_peer_addr(pid, addr.clone());
            }
        }

        let nodes: Vec<_> = rafts.into_iter().map(|(_, n)| n).collect();
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut ready = false;
        while Instant::now() < deadline {
            if let Some(leader) = nodes.iter().find(|n| n.is_leader())
                && leader.read_index().is_ok()
            {
                ready = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(ready, "3-node Raft leader failed to elect in time");

        Self {
            _dir: dir,
            servers,
            rafts: nodes,
            addrs,
        }
    }
}

impl Drop for ThreeNodeRaftData {
    fn drop(&mut self) {
        for s in self.servers.drain(..) {
            s.shutdown();
        }
        for r in self.rafts.drain(..) {
            r.shutdown();
        }
    }
}

struct KeepAliveClient {
    addr: SocketAddr,
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl KeepAliveClient {
    fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).expect("connect api");
        stream.set_nodelay(true).expect("set_nodelay");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("set_read_timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("set_write_timeout");
        let writer = stream.try_clone().expect("clone stream");
        Self {
            addr,
            reader: BufReader::new(stream),
            writer,
        }
    }

    fn request(&mut self, method: &str, path: &str, body: &str) -> u16 {
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {ADMIN_KEY}\r\nConnection: keep-alive\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            self.addr,
            body.len()
        );
        self.writer.write_all(req.as_bytes()).expect("write req");

        let mut line = String::new();
        self.reader.read_line(&mut line).expect("read status line");
        let status: u16 = line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("malformed HTTP status line: {line:?}"));

        let mut content_len: usize = 0;
        loop {
            line.clear();
            self.reader.read_line(&mut line).expect("read header");
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case("content-length")
            {
                content_len = v.trim().parse().expect("parse content-length");
            }
        }
        let mut resp_body = vec![0u8; content_len];
        if content_len > 0 {
            self.reader
                .read_exact(&mut resp_body)
                .expect("read response body");
        }
        black_box(&resp_body);
        status
    }
}

struct LatencySummary {
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
    mean_us: f64,
}

fn summarize(mut samples_ns: Vec<u64>) -> LatencySummary {
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let pct = |p: f64| -> f64 {
        let idx = (((n as f64) * p).ceil() as usize)
            .saturating_sub(1)
            .min(n - 1);
        samples_ns[idx] as f64 / 1_000.0
    };
    let sum: u128 = samples_ns.iter().map(|&v| u128::from(v)).sum();
    LatencySummary {
        p50_us: pct(0.50),
        p95_us: pct(0.95),
        p99_us: pct(0.99),
        mean_us: (sum as f64 / n as f64) / 1_000.0,
    }
}

struct BenchMockWorker {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl BenchMockWorker {
    fn start(log: SharedShardLog) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind bench mock worker");
        let addr = listener.local_addr().expect("mock worker local addr");
        log.register_worker(WorkerSummary {
            worker_id: BENCH_WORKER_ID,
            identity: "bench-fn-store-worker".into(),
            listen_addr: addr.to_string(),
            tunnel_addr: String::new(),
            arch: HostArch::X86_64,
            lease_term: LeaseTerm(1),
            total_cpu_millis: 64_000,
            free_cpu_millis: 64_000,
            total_memory_mib: 131_072,
            free_memory_mib: 131_072,
            reclaimable: false,
            draining: false,
            active_jobs: 0,
        });

        let stop = Arc::new(AtomicBool::new(false));
        let stop_loop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_loop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = incoming else {
                    break;
                };
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
                if stream.read_exact(&mut hdr_buf).is_err() {
                    continue;
                }
                let Ok(hdr) = FrameHeader::decode(&hdr_buf) else {
                    continue;
                };
                let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
                full.extend_from_slice(&hdr_buf);
                let mut payload = vec![0u8; hdr.payload_len as usize];
                if stream.read_exact(&mut payload).is_err() {
                    continue;
                }
                full.extend_from_slice(&payload);
                let Ok((_, WorkerMessage::TerminateRequest(req))) =
                    WorkerMessage::decode_frame(&full)
                else {
                    continue;
                };
                let _ = log.append_exit(
                    LeaderTerm(1),
                    ExitRecord {
                        record_version: RECORD_VERSION,
                        job_id: req.job_id,
                        reason: ExitReason::Exited,
                        worker_id: BENCH_WORKER_ID,
                        epoch: PlacementEpoch(1),
                        attempt: Attempt(1),
                        exit_code: 0,
                        exited_at_unix_ms: 1_700_000_001_000,
                        cpu_usec_total: 0,
                        mem_byte_ms_total: 0,
                    },
                );
                let reply = WorkerMessage::TerminateResponse(TerminateResponse {
                    job_id: req.job_id,
                    status: TerminateStatus::AlreadyExited,
                });
                if let Ok(wire) = reply.encode_frame(hdr.correlation_id) {
                    let _ = stream.write_all(&wire);
                }
            }
        });

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for BenchMockWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn place_pending_jobs(log: &SharedShardLog) {
    for job in log.list_jobs() {
        if job.state == JobState::Pending
            && log
                .append_placement(
                    LeaderTerm(1),
                    PlacementRecord::assigned(
                        job.job_id,
                        BENCH_WORKER_ID,
                        Attempt(1),
                        PlacementEpoch(1),
                        0,
                        0,
                        1_000,
                    ),
                )
                .is_ok()
        {
            log.report_ready(ReadyReport {
                job_id: job.job_id,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                ready: true,
                control_endpoint: format!(
                    "unix:///tmp/bench-fn-{}-{}.sock",
                    job.job_id.shard, job.job_id.sequence
                ),
                error_code: 0,
                error_message: String::new(),
            });
        }
    }
}

fn bench_backing(label: &str, data_addrs: Vec<String>) {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let _mock_worker = BenchMockWorker::start(log.clone());
    let mut log_server = LogServer::bind("127.0.0.1:0", log.clone()).expect("bind LogServer");
    let mut cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::RemoteLog(log_server.local_addr()),
    )
    .with_api_key(Some(ADMIN_KEY.into()));
    if !data_addrs.is_empty() {
        cfg = cfg.with_data_addrs(data_addrs);
    }
    let mut api = ApiServer::start(cfg).expect("start ApiServer");

    let mut cli = KeepAliveClient::connect(api.local_addr());
    let create_body = format!(
        r#"{{"name":"bench-fn","spec_digest":"{SPEC_DIGEST}","queue_object_id":1001,"min_replicas":0,"max_replicas":16}}"#
    );
    let status = cli.request("POST", "/v1/functions", &create_body);
    assert_eq!(status, 201, "{label}: create failed");

    // 1. Benchmark PATCH /v1/functions/bench-fn (alternating buffer_replicas so every patch writes).
    let patch_bodies = [r#"{"buffer_replicas":1}"#, r#"{"buffer_replicas":2}"#];
    for i in 0..WARMUP_OPS {
        let s = cli.request("PATCH", "/v1/functions/bench-fn", patch_bodies[i & 1]);
        assert_eq!(s, 200, "{label}: warmup patch failed");
    }
    let mut patch_ns = Vec::with_capacity(MEASURED_OPS);
    for i in 0..MEASURED_OPS {
        let t0 = Instant::now();
        let s = cli.request("PATCH", "/v1/functions/bench-fn", patch_bodies[i & 1]);
        let elapsed = t0.elapsed().as_nanos() as u64;
        assert_eq!(s, 200, "{label}: measured patch failed at iter {i}");
        patch_ns.push(elapsed);
    }
    let patch_stats = summarize(patch_ns);

    // 2. Benchmark no-op POST /v1/internal/functions/scale (desired_replicas=0, live=0 -> no CAS).
    let scale_body = r#"{"tenant_id":0,"name":"bench-fn","revision":1,"desired_replicas":0,"sample":{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":1700000000100}}"#;
    for _ in 0..WARMUP_OPS {
        let s = cli.request("POST", "/v1/internal/functions/scale", scale_body);
        assert_eq!(s, 200, "{label}: warmup scale failed");
    }
    let mut scale_ns = Vec::with_capacity(MEASURED_OPS);
    for i in 0..MEASURED_OPS {
        let t0 = Instant::now();
        let s = cli.request("POST", "/v1/internal/functions/scale", scale_body);
        let elapsed = t0.elapsed().as_nanos() as u64;
        assert_eq!(s, 200, "{label}: measured scale failed at iter {i}");
        scale_ns.push(elapsed);
    }
    let scale_stats = summarize(scale_ns);

    // 3. Benchmark POST /v1/internal/functions/scale from n=1 to n+1=2 and back to n=1.
    // Under the intent-in-entry rule, each scale-up performs two durable CAS writes (reserve
    // pending slot, then attach created job) and each scale-down performs two durable CAS writes
    // (mark victim stopping, then record terminate_delivered).
    let scale_one_body = r#"{"tenant_id":0,"name":"bench-fn","revision":1,"desired_replicas":1,"sample":{"queued":1,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":1700000000200}}"#;
    let scale_two_body = r#"{"tenant_id":0,"name":"bench-fn","revision":1,"desired_replicas":2,"sample":{"queued":2,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":1700000000300}}"#;
    let s = cli.request("POST", "/v1/internal/functions/scale", scale_one_body);
    assert_eq!(s, 200, "{label}: seed scale 0->1 failed");
    place_pending_jobs(&log);

    for i in 0..WARMUP_OPS {
        let s_up = cli.request("POST", "/v1/internal/functions/scale", scale_two_body);
        assert_eq!(s_up, 200, "{label}: warmup scale 1->2 failed at iter {i}");
        place_pending_jobs(&log);
        let s_down = cli.request("POST", "/v1/internal/functions/scale", scale_one_body);
        assert_eq!(s_down, 200, "{label}: warmup scale 2->1 failed at iter {i}");
    }
    let mut scale_up_ns = Vec::with_capacity(MEASURED_OPS);
    let mut scale_down_ns = Vec::with_capacity(MEASURED_OPS);
    for i in 0..MEASURED_OPS {
        let t0 = Instant::now();
        let s_up = cli.request("POST", "/v1/internal/functions/scale", scale_two_body);
        let elapsed_up = t0.elapsed().as_nanos() as u64;
        assert_eq!(s_up, 200, "{label}: measured scale 1->2 failed at iter {i}");
        scale_up_ns.push(elapsed_up);
        place_pending_jobs(&log);

        let t1 = Instant::now();
        let s_down = cli.request("POST", "/v1/internal/functions/scale", scale_one_body);
        let elapsed_down = t1.elapsed().as_nanos() as u64;
        assert_eq!(
            s_down, 200,
            "{label}: measured scale 2->1 failed at iter {i}"
        );
        scale_down_ns.push(elapsed_down);
    }
    let scale_up_stats = summarize(scale_up_ns);
    let scale_down_stats = summarize(scale_down_ns);

    println!(
        "{label:<16} patch        n={MEASURED_OPS}: p50 {:>8.1} us, p95 {:>8.1} us, p99 {:>8.1} us, mean {:>8.1} us",
        patch_stats.p50_us, patch_stats.p95_us, patch_stats.p99_us, patch_stats.mean_us
    );
    println!(
        "{label:<16} scale(noop)  n={MEASURED_OPS}: p50 {:>8.1} us, p95 {:>8.1} us, p99 {:>8.1} us, mean {:>8.1} us",
        scale_stats.p50_us, scale_stats.p95_us, scale_stats.p99_us, scale_stats.mean_us
    );
    println!(
        "{label:<16} scale(1->2)  n={MEASURED_OPS}: p50 {:>8.1} us, p95 {:>8.1} us, p99 {:>8.1} us, mean {:>8.1} us",
        scale_up_stats.p50_us, scale_up_stats.p95_us, scale_up_stats.p99_us, scale_up_stats.mean_us
    );
    println!(
        "{label:<16} scale(2->1)  n={MEASURED_OPS}: p50 {:>8.1} us, p95 {:>8.1} us, p99 {:>8.1} us, mean {:>8.1} us",
        scale_down_stats.p50_us,
        scale_down_stats.p95_us,
        scale_down_stats.p99_us,
        scale_down_stats.mean_us
    );

    drop(cli);
    api.shutdown();
    log_server.shutdown();
}

fn main() {
    println!(
        "function_store benchmark (warmup={WARMUP_OPS}, n={MEASURED_OPS}, HTTP/1.1 keep-alive c=1, loopback TCP, WAL fdatasync)"
    );
    bench_backing("memory", Vec::new());

    let single = SingleNodeData::start();
    bench_backing("data-1node", vec![single.addr.clone()]);
    drop(single);

    let raft3 = ThreeNodeRaftData::start();
    bench_backing("data-3node-raft", raft3.addrs.clone());
    drop(raft3);
}
