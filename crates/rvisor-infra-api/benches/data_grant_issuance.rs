//! Same-run latency benchmark for Wave 3B Deliverable D10 (`#2116`, `#1606`, `#3119`):
//!
//! Measures in one invocation:
//! 1. `DataGrant` mint + Ed25519 sign + wire encode (`mint_job_data_grant_from_location`) and
//!    `DataGrantVerifier::verify` latency across `1`, `8`, and `64` object entries.
//! 2. End-to-end job location lookup (`QueryJobLocation`) + worker SPIFFE URI resolution +
//!    `DataGrant` issuance latency (local vs cross-region audience), both over direct
//!    `LogClient` RPC and over HTTP/1.1 keep-alive `POST /internal/v1/sandboxes/<job_id>/data-grants`
//!    at `10` and `1,000` registered workers.
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-infra-api --bench data_grant_issuance
//! ```

#![forbid(unsafe_code)]

use std::hint::black_box;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, DEFAULT_DATA_GRANT_TTL_MS, DataGrantIssueParams,
    mint_job_data_grant_from_location,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{LogClient, LogServer, ShardLog, SharedShardLog};
use rvisor_infra_svid::{DataGrantIssuer, DataGrantKeyPair, DataGrantVerifier};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, DATA_GRANT_OP_READ,
    DATA_GRANT_OP_WRITE, DataGrantEntry, GpuKind, HashAlgorithm, HostArch, JobCreateRequest, JobId,
    JobKind, JobRuntime, JobTier, LeaderTerm, LeaseTerm, PlacementEpoch, PlacementRecord,
    PreemptionOutcome, RECORD_VERSION, WorkerId, pack_shard_id,
};

const REGION: u8 = 3;
const TERM: LeaderTerm = LeaderTerm(1);
const ADMIN_TOKEN: &str = "bench-data-grant-admin-token";
const LOCAL_AUDIENCE: &str = "rvisor.us-east/data";
const REMOTE_AUDIENCE: &str = "rvisor.eu-west/data";
const NOW_MS: u64 = 1_750_000_000_000;

struct Stats {
    ops_per_sec: f64,
    mean_us: f64,
    p50_us: f64,
    p99_us: f64,
}

fn summarize(samples_ns: &mut [u64], total: Duration) -> Stats {
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let p50_us = samples_ns[n / 2] as f64 / 1_000.0;
    let p99_us = samples_ns[(n * 99) / 100] as f64 / 1_000.0;
    let mean_us = (total.as_secs_f64() * 1_000_000.0) / n as f64;
    let ops_per_sec = n as f64 / total.as_secs_f64();
    Stats {
        ops_per_sec,
        mean_us,
        p50_us,
        p99_us,
    }
}

fn make_worker(worker_id: WorkerId) -> WorkerSummary {
    let hi = (worker_id / 250) % 250;
    let lo = (worker_id % 250) + 1;
    WorkerSummary {
        worker_id,
        identity: format!("w-{worker_id:05}"),
        spiffe_uri: format!("spiffe://rvisor.local/region/us-east/worker/w-{worker_id:05}"),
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
        request_id: [0x6b; 16],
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
        environment_id: 0,
        mesh_ids: [0; 4],
        batch_start_deadline_unix_ms: 0,
        attribution_id: [0; 16],
        expected_incarnation: 0,
        origin_request_id: [0; 16],
    };
    let created = log.append_create(None, create, NOW_MS).unwrap();
    let job_id = created.job_id;
    let placement = PlacementRecord::assigned(
        job_id,
        worker_id,
        Attempt(1),
        PlacementEpoch(1),
        job_id.private_network_id().unwrap(),
        0,
        NOW_MS + 1,
    );
    log.append_placement(TERM, placement).unwrap();
    job_id
}

fn make_entries(count: usize) -> Vec<DataGrantEntry> {
    (0..count)
        .map(|i| {
            DataGrantEntry::new(
                (i as u64) + 100,
                ((i % 8) + 1) as u8,
                DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE,
            )
        })
        .collect()
}

fn make_entries_json(count: usize, audience: Option<&str>) -> String {
    let mut entries = String::from("[");
    for i in 0..count {
        if i > 0 {
            entries.push(',');
        }
        let oid = (i as u64) + 100;
        let kind = (i % 8) + 1;
        entries.push_str(&format!(r#"{{"object_id":{oid},"kind":{kind},"ops":3}}"#));
    }
    entries.push(']');
    match audience {
        Some(aud) => format!(r#"{{"audience":"{aud}","ttl_ms":60000,"entries":{entries}}}"#),
        None => format!(r#"{{"ttl_ms":60000,"entries":{entries}}}"#),
    }
}

fn bench_crypto_and_wire(issuer: &DataGrantIssuer, verifier: &DataGrantVerifier) {
    let shard_id = pack_shard_id(REGION, 1).unwrap();
    let log = SharedShardLog::new(ShardLog::in_memory(shard_id, TERM));
    log.register_worker(make_worker(1));
    let job_id = make_placed_job(&log, 1);
    let loc = log.query_job_location(job_id);

    let warmup = 200usize;
    let iters = 2_000usize;

    for entry_count in [1usize, 8, 64] {
        let params = DataGrantIssueParams {
            audience: None,
            namespace: Some("tenant-42".into()),
            ttl_ms: Some(60_000),
            ephemeral_kinds: 0,
            entries: make_entries(entry_count),
        };

        for _ in 0..warmup {
            let issued = mint_job_data_grant_from_location(
                issuer,
                Some(LOCAL_AUDIENCE),
                DEFAULT_DATA_GRANT_TTL_MS,
                NOW_MS,
                &loc,
                Some(42),
                &params,
            )
            .unwrap();
            let verified = verifier.verify(&issued.signed_bytes, NOW_MS + 1).unwrap();
            black_box(verified);
        }

        let mut mint_samples = Vec::with_capacity(iters);
        let mut verify_samples = Vec::with_capacity(iters);
        let mut wire_bytes = 0usize;

        let t_mint = Instant::now();
        let mut last_signed = Vec::new();
        for _ in 0..iters {
            let t0 = Instant::now();
            let issued = mint_job_data_grant_from_location(
                issuer,
                Some(LOCAL_AUDIENCE),
                DEFAULT_DATA_GRANT_TTL_MS,
                NOW_MS,
                &loc,
                Some(42),
                &params,
            )
            .unwrap();
            mint_samples.push(t0.elapsed().as_nanos() as u64);
            wire_bytes = issued.signed_bytes.len();
            last_signed = black_box(issued.signed_bytes);
        }
        let mint_stats = summarize(&mut mint_samples, t_mint.elapsed());

        let t_verify = Instant::now();
        for _ in 0..iters {
            let t0 = Instant::now();
            let verified = verifier
                .verify(black_box(&last_signed), NOW_MS + 1)
                .unwrap();
            verify_samples.push(t0.elapsed().as_nanos() as u64);
            black_box(verified);
        }
        let verify_stats = summarize(&mut verify_samples, t_verify.elapsed());

        println!(
            "crypto_wire entries={entry_count:2} bytes={wire_bytes:4} iters={iters:4}  \
             mint+sign+encode={:8.1} ops/s (p50={:6.2} us, p99={:6.2} us, mean={:6.2} us)  |  \
             verify={:8.1} ops/s (p50={:6.2} us, p99={:6.2} us, mean={:6.2} us)",
            mint_stats.ops_per_sec,
            mint_stats.p50_us,
            mint_stats.p99_us,
            mint_stats.mean_us,
            verify_stats.ops_per_sec,
            verify_stats.p50_us,
            verify_stats.p99_us,
            verify_stats.mean_us,
        );
    }
}

fn send_keepalive_post(
    writer: &mut TcpStream,
    reader: &mut BufReader<TcpStream>,
    request_bytes: &[u8],
) -> u16 {
    writer.write_all(request_bytes).unwrap();
    writer.flush().unwrap();

    let mut status_line = String::new();
    reader.read_line(&mut status_line).unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();

    let mut content_len = 0usize;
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
    let mut body = vec![0u8; content_len];
    reader.read_exact(&mut body).unwrap();
    black_box(body);
    status
}

fn bench_e2e_lookup_and_issue(
    issuer: Arc<DataGrantIssuer>,
    worker_count: u64,
    rpc_iters: usize,
    http_iters: usize,
) {
    let shard_id = pack_shard_id(REGION, 2).unwrap();
    let log = SharedShardLog::new(ShardLog::in_memory(shard_id, TERM));
    for wid in 1..=worker_count {
        log.register_worker(make_worker(wid));
    }
    let target_worker = worker_count;
    let job_id = make_placed_job(&log, target_worker);
    let log_server = LogServer::bind("127.0.0.1:0", log).unwrap();

    // 1. Direct LogClient::query_job_location + mint_job_data_grant_from_location
    //    (local vs cross-region audience).
    let mut client = LogClient::connect(log_server.local_addr(), Duration::from_secs(5)).unwrap();
    let entries_8 = make_entries(8);
    for (label, audience_override) in [
        ("local", None),
        ("cross_region", Some(REMOTE_AUDIENCE.to_owned())),
    ] {
        let params = DataGrantIssueParams {
            audience: audience_override,
            namespace: Some("tenant-42".into()),
            ttl_ms: Some(60_000),
            ephemeral_kinds: 0,
            entries: entries_8.clone(),
        };
        for _ in 0..50 {
            let loc = client.query_job_location(job_id).unwrap();
            let issued = mint_job_data_grant_from_location(
                &issuer,
                Some(LOCAL_AUDIENCE),
                DEFAULT_DATA_GRANT_TTL_MS,
                NOW_MS,
                &loc,
                None,
                &params,
            )
            .unwrap();
            black_box(issued);
        }
        let mut samples = Vec::with_capacity(rpc_iters);
        let t_start = Instant::now();
        for _ in 0..rpc_iters {
            let t0 = Instant::now();
            let loc = client.query_job_location(job_id).unwrap();
            let issued = mint_job_data_grant_from_location(
                &issuer,
                Some(LOCAL_AUDIENCE),
                DEFAULT_DATA_GRANT_TTL_MS,
                NOW_MS,
                &loc,
                None,
                &params,
            )
            .unwrap();
            samples.push(t0.elapsed().as_nanos() as u64);
            black_box(issued);
        }
        let st = summarize(&mut samples, t_start.elapsed());
        println!(
            "rpc_lookup_issue workers={worker_count:4} aud={label:12} entries= 8 iters={rpc_iters:4}  \
             ={:8.1} ops/s (p50={:6.1} us, p99={:6.1} us, mean={:6.1} us)",
            st.ops_per_sec, st.p50_us, st.p99_us, st.mean_us,
        );
    }

    // 2. End-to-end HTTP/1.1 keep-alive POST /internal/v1/sandboxes/<job_id>/data-grants
    //    (local vs cross-region audience).
    let api = ApiServer::start(
        ApiConfig::new(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            ApiBackend::RemoteLog(log_server.local_addr()),
        )
        .with_api_key(Some(ADMIN_TOKEN.into()))
        .with_data_grant_issuer(issuer)
        .with_data_grant_audience(LOCAL_AUDIENCE),
    )
    .unwrap();

    for (label, audience_override) in [("local", None), ("cross_region", Some(REMOTE_AUDIENCE))] {
        let body = make_entries_json(8, audience_override);
        let request = format!(
            "POST /internal/v1/sandboxes/{job_id}/data-grants HTTP/1.1\r\n\
             Host: localhost\r\n\
             Authorization: Bearer {ADMIN_TOKEN}\r\n\
             Content-Type: application/json\r\n\
             Accept: application/json\r\n\
             Connection: keep-alive\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut writer = TcpStream::connect(api.internal_addr()).unwrap();
        writer.set_nodelay(true).unwrap();
        let mut reader = BufReader::new(writer.try_clone().unwrap());

        for _ in 0..50 {
            let status = send_keepalive_post(&mut writer, &mut reader, request.as_bytes());
            assert_eq!(status, 200);
        }

        let mut samples = Vec::with_capacity(http_iters);
        let t_start = Instant::now();
        for _ in 0..http_iters {
            let t0 = Instant::now();
            let status = send_keepalive_post(&mut writer, &mut reader, request.as_bytes());
            samples.push(t0.elapsed().as_nanos() as u64);
            assert_eq!(status, 200);
        }
        let st = summarize(&mut samples, t_start.elapsed());
        println!(
            "http_post_grant  workers={worker_count:4} aud={label:12} entries= 8 iters={http_iters:4}  \
             ={:8.1} req/s (p50={:6.1} us, p99={:6.1} us, mean={:6.1} us)",
            st.ops_per_sec, st.p50_us, st.p99_us, st.mean_us,
        );
    }
}

fn main() {
    println!("=== rvisor-infra-api data_grant_issuance (Wave 3B D10: #2116, #1606, #3119) ===");
    let kp = DataGrantKeyPair::generate(1).expect("generate DataGrantKeyPair");
    let pub_key = kp.public_key();
    let issuer = Arc::new(DataGrantIssuer::new(kp));
    let verifier = DataGrantVerifier::new([pub_key]);

    bench_crypto_and_wire(&issuer, &verifier);
    bench_e2e_lookup_and_issue(Arc::clone(&issuer), 10, 500, 500);
    bench_e2e_lookup_and_issue(issuer, 1_000, 500, 500);
}
