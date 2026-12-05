//! Same-run benchmark for `GET /v1/internal/locations/<job_id>` and its log read path
//! across fleet sizes up to 4,000 registered workers (Issue #2247).
//!
//! Compares in one invocation against the same live loopback `LogServer`:
//! 1. Legacy read path (`Ping` + `QueryJob` + `ListWorkers` + linear worker scan).
//! 2. Single-round-trip keyed read (`QueryJobLocation` + shard check).
//! 3. End-to-end HTTP/1.1 keep-alive `GET /v1/internal/locations/<job_id>` against `ApiServer`
//!    over `ApiBackend::RemoteLog` at 10 vs 4,000 registered workers.
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-infra-api --bench locations_perf
//! ```

#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use rvisor_infra_api::{ApiBackend, ApiConfig, ApiServer};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{LogClient, LogServer, ShardLog, SharedShardLog};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, GpuKind, HashAlgorithm,
    HostArch, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, LeaderTerm, LeaseTerm,
    PlacementEpoch, PlacementRecord, PreemptionOutcome, RECORD_VERSION, WorkerId, pack_shard_id,
};

const REGION: u8 = 3;
const TERM: LeaderTerm = LeaderTerm(1);
const ADMIN_TOKEN: &str = "bench-locations-admin-token";

struct Stats {
    ops_per_sec: f64,
    mean_us: f64,
    p50_us: f64,
    p99_us: f64,
}

fn summarize(samples_ns: &mut [u64], total: Duration) -> Stats {
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let p50 = samples_ns[n / 2] as f64 / 1_000.0;
    let p99 = samples_ns[(n * 99) / 100] as f64 / 1_000.0;
    let mean_us = (total.as_secs_f64() * 1_000_000.0) / n as f64;
    let ops_per_sec = n as f64 / total.as_secs_f64();
    Stats {
        ops_per_sec,
        mean_us,
        p50_us: p50,
        p99_us: p99,
    }
}

fn make_worker(worker_id: WorkerId) -> WorkerSummary {
    let hi = (worker_id / 250) % 250;
    let lo = (worker_id % 250) + 1;
    WorkerSummary {
        worker_id,
        identity: format!("spiffe://rvisor.local/worker/w-{worker_id:05}"),
        spiffe_uri: String::new(),
        listen_addr: format!("10.10.{hi}.{lo}:9000"),
        tunnel_addr: format!("10.10.{hi}.{lo}:7000"),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(1),
        total_cpu_millis: 32_000,
        free_cpu_millis: 24_000,
        total_memory_mib: 65_536,
        free_memory_mib: 49_152,
        reclaimable: false,
        draining: false,
        active_jobs: 4,
    }
}

fn make_placed_job(log: &SharedShardLog, worker_id: WorkerId) -> JobId {
    let create = JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 0,
        tenant_id: 42,
        request_id: [0x5a; 16],
        manifest_digest: [0; 32],
        spec_digest: [0x11; 32],
        cpu_millis: 1_000,
        memory_mib: 512,
        gpu_count: 0,
        gpu_kind: GpuKind::ANY,
        deadline_unix_ms: u64::MAX,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 7,
        mesh_ids: [(1u64 << 63) | 11, (1u64 << 63) | 22, 0, 0],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    let job_id = log
        .append_create(Some(TERM), create, 1_700_000_000_000)
        .unwrap()
        .job_id;
    let net_id = job_id.private_network_id().unwrap();
    log.append_placement(
        TERM,
        PlacementRecord::assigned(
            job_id,
            worker_id,
            Attempt(1),
            PlacementEpoch(1),
            net_id,
            0,
            1,
        ),
    )
    .unwrap();
    job_id
}

fn legacy_location_rpc(client: &mut LogClient, job_id: JobId) -> String {
    let (serving, _, _) = client.ping().unwrap();
    assert_eq!(serving, job_id.shard);
    let status = client.query_job(job_id).unwrap();
    let placement = status.placement.expect("placed");
    let workers = client.list_workers().unwrap();
    let worker = workers
        .into_iter()
        .find(|w| w.worker_id == placement.worker_id)
        .expect("worker registered");
    worker.tunnel_addr
}

fn keyed_location_rpc(client: &mut LogClient, job_id: JobId) -> String {
    let loc = client.query_job_location(job_id).unwrap();
    assert_eq!(loc.shard_id, job_id.shard);
    let worker = loc.worker.expect("worker registered");
    worker.tunnel_addr
}

fn bench_log_rpc_comparison(worker_count: u64, warmup: usize, iters: usize) {
    let shard = pack_shard_id(REGION, 0).unwrap();
    let log = SharedShardLog::new(ShardLog::in_memory(shard, TERM));
    for id in 1..=worker_count {
        log.register_worker(make_worker(id));
    }
    let target_worker = (worker_count / 2).max(1);
    let expected_tunnel = make_worker(target_worker).tunnel_addr;
    let job_id = make_placed_job(&log, target_worker);

    let mut server = LogServer::bind("127.0.0.1:0", log).unwrap();
    let mut client = LogClient::connect(server.local_addr(), Duration::from_secs(10)).unwrap();

    // Verify both paths agree before timing.
    assert_eq!(legacy_location_rpc(&mut client, job_id), expected_tunnel);
    assert_eq!(keyed_location_rpc(&mut client, job_id), expected_tunnel);

    // 1. Legacy path: Ping + QueryJob + ListWorkers + linear scan.
    for _ in 0..warmup {
        let addr = legacy_location_rpc(&mut client, job_id);
        std::hint::black_box(addr);
    }
    let mut legacy_samples = Vec::with_capacity(iters);
    let legacy_start = Instant::now();
    for _ in 0..iters {
        let t0 = Instant::now();
        let addr = legacy_location_rpc(&mut client, job_id);
        std::hint::black_box(addr);
        legacy_samples.push(t0.elapsed().as_nanos() as u64);
    }
    let legacy_total = legacy_start.elapsed();
    let legacy = summarize(&mut legacy_samples, legacy_total);

    // 2. Single-RTT keyed path: QueryJobLocation + shard check.
    for _ in 0..warmup {
        let addr = keyed_location_rpc(&mut client, job_id);
        std::hint::black_box(addr);
    }
    let mut keyed_samples = Vec::with_capacity(iters);
    let keyed_start = Instant::now();
    for _ in 0..iters {
        let t0 = Instant::now();
        let addr = keyed_location_rpc(&mut client, job_id);
        std::hint::black_box(addr);
        keyed_samples.push(t0.elapsed().as_nanos() as u64);
    }
    let keyed_total = keyed_start.elapsed();
    let keyed = summarize(&mut keyed_samples, keyed_total);

    let speedup = keyed.ops_per_sec / legacy.ops_per_sec;
    println!(
        "log_rpc  workers={worker_count:>5}  iters={iters:>4}  \
         legacy(Ping+QueryJob+ListWorkers)={:>8.1} ops/s (p50={:>8.1} us, p99={:>8.1} us, mean={:>8.1} us)  |  \
         after(QueryJobLocation)={:>8.1} ops/s (p50={:>6.1} us, p99={:>6.1} us, mean={:>6.1} us)  |  \
         speedup={speedup:.2}x",
        legacy.ops_per_sec,
        legacy.p50_us,
        legacy.p99_us,
        legacy.mean_us,
        keyed.ops_per_sec,
        keyed.p50_us,
        keyed.p99_us,
        keyed.mean_us,
    );

    server.shutdown();
}

fn send_http_location(
    stream: &mut TcpStream,
    reader: &mut BufReader<TcpStream>,
    req_bytes: &[u8],
    body_buf: &mut Vec<u8>,
) -> u16 {
    stream.write_all(req_bytes).unwrap();
    let mut status_line = String::new();
    reader.read_line(&mut status_line).unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("HTTP status")
        .parse()
        .unwrap();
    let mut content_len: usize = 0;
    let mut line = String::new();
    loop {
        line.clear();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" || line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap();
        }
    }
    body_buf.resize(content_len, 0);
    reader.read_exact(body_buf).unwrap();
    status
}

fn bench_http_locations_route(worker_count: u64, warmup: usize, iters: usize) {
    let shard = pack_shard_id(REGION, 0).unwrap();
    let log = SharedShardLog::new(ShardLog::in_memory(shard, TERM));
    for id in 1..=worker_count {
        log.register_worker(make_worker(id));
    }
    let target_worker = (worker_count / 2).max(1);
    let expected_tunnel = make_worker(target_worker).tunnel_addr;
    let job_id = make_placed_job(&log, target_worker);

    let mut log_server = LogServer::bind("127.0.0.1:0", log).unwrap();
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
            ApiBackend::RemoteLog(log_server.local_addr()),
        )
        .with_api_key(Some(ADMIN_TOKEN.to_owned())),
    )
    .unwrap();

    let mut stream = TcpStream::connect(api.local_addr()).unwrap();
    stream.set_nodelay(true).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let req = format!(
        "GET /v1/internal/locations/{job_id} HTTP/1.1\r\n\
         Host: {}\r\n\
         Authorization: Bearer {ADMIN_TOKEN}\r\n\
         Connection: keep-alive\r\n\r\n",
        api.local_addr()
    );
    let req_bytes = req.as_bytes();
    let mut body = Vec::with_capacity(512);

    // Sanity check response payload.
    let status = send_http_location(&mut stream, &mut reader, req_bytes, &mut body);
    assert_eq!(status, 200);
    let body_str = std::str::from_utf8(&body).unwrap();
    assert!(
        body_str.contains(&format!(r#""tunnel_addr":"{expected_tunnel}""#)),
        "{body_str}"
    );

    for _ in 0..warmup {
        let status = send_http_location(&mut stream, &mut reader, req_bytes, &mut body);
        assert_eq!(status, 200);
    }
    let mut samples = Vec::with_capacity(iters);
    let t_start = Instant::now();
    for _ in 0..iters {
        let t0 = Instant::now();
        let status = send_http_location(&mut stream, &mut reader, req_bytes, &mut body);
        assert_eq!(status, 200);
        std::hint::black_box(&body);
        samples.push(t0.elapsed().as_nanos() as u64);
    }
    let total = t_start.elapsed();
    let stats = summarize(&mut samples, total);

    println!(
        "http_get workers={worker_count:>5}  iters={iters:>4}  \
         GET /v1/internal/locations/<job_id>={:>8.1} req/s (p50={:>6.1} us, p99={:>6.1} us, mean={:>6.1} us)",
        stats.ops_per_sec, stats.p50_us, stats.p99_us, stats.mean_us
    );

    drop(reader);
    drop(stream);
    drop(api);
    log_server.shutdown();
}

fn main() {
    println!("=== rvisor-infra-api locations_perf (Issue #2247) ===");
    for &(workers, warmup, iters) in &[
        (10u64, 50usize, 500usize),
        (500, 30, 300),
        (2_000, 20, 200),
        (4_000, 10, 150),
    ] {
        bench_log_rpc_comparison(workers, warmup, iters);
    }
    for &(workers, warmup, iters) in &[(10u64, 100usize, 1_000usize), (4_000, 100, 1_000)] {
        bench_http_locations_route(workers, warmup, iters);
    }
}
