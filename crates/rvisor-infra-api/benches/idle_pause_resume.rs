#![forbid(unsafe_code)]

//! Benchmark for Wave 3B D3 (`#2891` + `#3119`):
//! - `IdleActivityTracker::observe_dataplane_activity`, `observe_dataplane_activity_batch`,
//!   and `claim_due_pauses` throughput/latency across 100, 1,000, and 5,000 sandboxes.
//! - End-to-end internal `POST /internal/v1/sandboxes/<job_id>/resume?wait=false` with scoped
//!   `RouterToken` authentication + immediate ready-push `directory_version` wake latency.

use std::hint::black_box;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, IdleActivityTracker, IdlePausePolicy, TenantQuotaMode,
    TenantRecord, TenantRegistry, TierQuota,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{LogServer, ReadyReport, ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, HostArch, JobActivitySample, JobId, LeaderTerm, LeaseTerm,
    PlacementEpoch, PlacementRecord, RECORD_VERSION,
};

const SANDBOX_COUNTS: &[usize] = &[100, 1_000, 5_000];
const WARMUP_ITERS: usize = 32;
const SAMPLE_ITERS: usize = 250;

fn percentile_ns(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) * pct) / 100;
    sorted[idx]
}

fn measure_ns<F: FnMut()>(iters: usize, mut f: F) -> (u64, u64, u64) {
    for _ in 0..WARMUP_ITERS {
        f();
    }
    let mut samples = Vec::with_capacity(iters);
    let mut sum = 0u128;
    for _ in 0..iters {
        let t0 = Instant::now();
        f();
        let ns = t0.elapsed().as_nanos() as u64;
        sum += u128::from(ns);
        samples.push(ns);
    }
    samples.sort_unstable();
    let mean = (sum / iters.max(1) as u128) as u64;
    (
        percentile_ns(&samples, 50),
        percentile_ns(&samples, 95),
        mean,
    )
}

fn bench_idle_tracker(count: usize) {
    let tracker = Arc::new(IdleActivityTracker::new());
    let policy = IdlePausePolicy::new_unchecked(60_000, true, true);
    let mut samples = Vec::with_capacity(count);
    for i in 0..count {
        let job_id = JobId::new((i % 8) as u16, (i + 1) as u64);
        tracker.register(job_id, 1, policy, 1_000_000);
        samples.push(JobActivitySample {
            job_id,
            last_active_ms: 1_010_000,
        });
    }

    let mut tick = 1u64;
    let (batch_p50, batch_p95, batch_mean) = measure_ns(SAMPLE_ITERS, || {
        for s in &mut samples {
            s.last_active_ms = 1_010_000 + tick;
        }
        black_box(tracker.observe_dataplane_activity_batch(&samples));
        tick += 1;
    });

    let first_job = JobId::new(0, 1);
    let mut single_ts = 2_000_000u64;
    let (single_p50, single_p95, single_mean) = measure_ns(SAMPLE_ITERS, || {
        single_ts += 1;
        tracker.observe_dataplane_activity(first_job, single_ts);
    });

    // Sweep when all sandboxes are kept alive by dataplane activity (0 due).
    let sweep_now = 1_010_000 + tick + 5_000;
    let (sweep_p50, sweep_p95, sweep_mean) = measure_ns(SAMPLE_ITERS, || {
        black_box(tracker.claim_due_pauses(sweep_now));
    });

    println!(
        "idle_tracker count={count:>4} | \
         observe_single p50={single_p50:>6}ns p95={single_p95:>6}ns mean={single_mean:>6}ns | \
         observe_batch p50={batch_p50:>7}ns p95={batch_p95:>7}ns mean={batch_mean:>7}ns | \
         claim_due(0) p50={sweep_p50:>7}ns p95={sweep_p95:>7}ns mean={sweep_mean:>7}ns"
    );
}

fn http_req(addr: SocketAddr, bearer: &str, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).expect("connect api");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {bearer}\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).expect("write request");
    let mut reader = BufReader::new(s);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("parse status");
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).expect("header line");
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
    }
    let mut resp_body = String::new();
    reader.read_to_string(&mut resp_body).expect("read body");
    (status, resp_body)
}

fn extract_json_str(body: &str, key: &str) -> String {
    let pat = format!(r#""{key}":""#);
    let rest = body
        .split_once(&pat)
        .unwrap_or_else(|| panic!("missing key {key} in {body}"))
        .1;
    rest.split_once('"').expect("closing quote").0.to_owned()
}

fn bench_router_token_resume_ready_push() {
    const TERM: LeaderTerm = LeaderTerm(1);
    const TENANT_ID: u64 = 10;
    const ADMIN_KEY: &str = "bench-admin-key";
    const TENANT_KEY: &str = "bench-tenant-key-0123456789";

    let log = SharedShardLog::new(ShardLog::in_memory(0, TERM));
    let mut log_server = LogServer::bind("127.0.0.1:0", log.clone()).expect("start log");
    log.register_worker(WorkerSummary {
        worker_id: 1,
        identity: "bench-worker".into(),
        listen_addr: "127.0.0.1:1".into(),
        tunnel_addr: String::new(),
        spiffe_uri: String::new(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(1),
        total_cpu_millis: 8000,
        free_cpu_millis: 8000,
        total_memory_mib: 16384,
        free_memory_mib: 16384,
        reclaimable: false,
        draining: false,
        active_jobs: 0,
    });

    let registry = TenantRegistry::new();
    let mut tenant = TenantRecord::new(TENANT_ID, "bench-tenant", TenantQuotaMode::HomeShard);
    tenant.on_demand = TierQuota::unlimited();
    tenant.spot = TierQuota::unlimited();
    registry.create_tenant(tenant).expect("create tenant");
    registry
        .register_api_key(TENANT_ID, "default", TENANT_KEY)
        .expect("register key");

    let clock = Arc::new(AtomicU64::new(500_000));
    let clock_fn = {
        let c = Arc::clone(&clock);
        Arc::new(move || c.load(Ordering::Acquire))
    };
    let cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::RemoteLog(log_server.local_addr()),
    )
    .with_api_key(Some(ADMIN_KEY.to_owned()))
    .with_tenants(registry)
    .with_clock(clock_fn)
    .with_idle_pause_sweep_interval(None);

    let mut api = ApiServer::start(cfg).expect("start api");
    let pub_addr = api.local_addr();
    let int_addr = api.internal_addr();

    let (st, body) = http_req(
        pub_addr,
        TENANT_KEY,
        "POST",
        "/v1/sandboxes",
        r#"{"auto_pause":true,"idle_timeout_ms":5000,"auto_resume":true}"#,
    );
    assert_eq!(st, 201, "{body}");
    let job_id: JobId = extract_json_str(&body, "job_id").parse().expect("job_id");

    let (st, tunnel_body) = http_req(
        pub_addr,
        TENANT_KEY,
        "PUT",
        &format!("/v1/sandboxes/{job_id}/tunnels/8080"),
        r#"{"auth":"public"}"#,
    );
    assert_eq!(st, 201, "{tunnel_body}");
    let host = extract_json_str(&tunnel_body, "hostname");
    let label = host.split('.').next().expect("label");
    let service_id = format!("tunnel-{label}");
    let router_tok = api
        .router_tokens()
        .issue(TENANT_ID, &service_id, "bench-router", 500_000)
        .expect("issue router token");

    let mut samples_us = Vec::with_capacity(20);
    let mut epoch = 1u64;
    log.append_placement(
        TERM,
        PlacementRecord::assigned(job_id, 1, Attempt(1), PlacementEpoch(epoch), 0, 0, 1_000),
    )
    .expect("initial placement");
    for iter in 0..20u64 {
        // Stop (`ExitReason::Moved`) with a snapshot so the sandbox is resumable.
        let snap = rvisor_protocol::BlobId::new(
            rvisor_protocol::BlobTag::new(
                rvisor_protocol::HashAlgorithm::Sha256Leaf,
                rvisor_protocol::BlobClass::Index,
            ),
            [0xAB; 32],
        );
        log.append_exit_with_result(
            TERM,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Moved,
                worker_id: 1,
                epoch: PlacementEpoch(epoch),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 500_000 + iter * 10_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            Some(snap),
        )
        .expect("exit moved");
        // Ensure tunnel is marked inactive before timing resume.
        let _ = api.sweep_idle_pauses_once(510_000 + iter * 10_000);
        let ver_before = api.ingress().directory_version();

        clock.store(511_000 + iter * 10_000, Ordering::Release);
        let t0 = Instant::now();
        let (st, rbody) = http_req(
            int_addr,
            &router_tok.token,
            "POST",
            &format!("/internal/v1/sandboxes/{job_id}/resume?wait=false"),
            r#"{"wait":false}"#,
        );
        assert!(matches!(st, 200..=202), "status={st} body={rbody}");

        epoch += 1;
        log.append_placement(
            TERM,
            PlacementRecord::assigned(job_id, 1, Attempt(1), PlacementEpoch(epoch), 0, 0, 1_000),
        )
        .expect("resume placement");
        log.report_ready(ReadyReport {
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(epoch),
            ready: true,
            control_endpoint: "unix:///run/rvisor/w.sock".into(),
            error_code: 0,
            error_message: String::new(),
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while api.ingress().directory_version() <= ver_before && Instant::now() < deadline {
            thread::sleep(Duration::from_micros(200));
        }
        let elapsed_us = t0.elapsed().as_micros() as u64;
        samples_us.push(elapsed_us);
    }

    samples_us.sort_unstable();
    let p50 = percentile_ns(&samples_us, 50);
    let p95 = percentile_ns(&samples_us, 95);
    let mean = (samples_us.iter().map(|&v| u128::from(v)).sum::<u128>()
        / samples_us.len().max(1) as u128) as u64;
    println!(
        "router_token_resume_ready_push (n={}) | p50={p50}us p95={p95}us mean={mean}us",
        samples_us.len()
    );

    api.shutdown();
    log_server.shutdown();
}

fn main() {
    println!("== rvisor-infra-api idle_pause_resume benchmark ==");
    for &count in SANDBOX_COUNTS {
        bench_idle_tracker(count);
    }
    bench_router_token_resume_ready_push();
}
