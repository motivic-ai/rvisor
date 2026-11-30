#![forbid(unsafe_code)]

//! Committed reproducible `--release` performance benchmark for `rvisor-infra-api`.
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-infra-api --bench api_perf
//! ```
//!
//! Uses ephemeral `127.0.0.1:0` loopback listeners, unique PID+counter temp directories
//! cleaned on drop, RAII shutdown guards (zero leaked threads or servers), explicit warmup
//! exclusion, and `std::hint::black_box`.
//!
//! Covers all five core API hot paths in a single run:
//! 1. Multi-shard HTTP/1.1 keep-alive `POST /v1/sandboxes` ingest (1 shard vs 4 shards,
//!    real `LogServer` shards with buffered WAL, `MultiShardBackend`, `SplitAcrossShards`,
//!    salted SHA-256 structured tenant bearer auth, atomic dual token-bucket rate limiter,
//!    per-tenant quota accounting, `c=1` and `c=8`, `N=4,000` creates/config, verifying
//!    `duplicates == 0` and `losses == 0`; plus `batch_window=0 us` vs default `500 us`).
//! 2. `IngressDirectory::lookup` & `CertificateKeySource::fetch_for_sni_signer` across
//!    `R=1,000` vs `R=10,000` registered routes (custom-domain hit and platform wildcard
//!    fallback hit).
//! 3. `TenantAliasDirectory::lookup_by_network_owner` across `A=10,000` aliases (hit & miss).
//! 4. Internal signer hot path: in-process `validate_tls13_server_cert_verify_payload`,
//!    salted SHA-256 `TenantRegistry::authenticate_token`, atomic dual-bucket
//!    `TenantRegistry::try_reserve_create`, and live HTTP/1.1 keep-alive
//!    `POST /v1/internal/ingress/sign` (`c=1` and `c=8`, `N=4,000` signs/config) with
//!    constant-time `ingress_signer_token` auth, `SignRateLimiter`, and fast mock
//!    `IngressRemoteSigner`.
//! 5. Same-run HTTP/1.1 keep-alive JSON `POST /v1/sandboxes` vs `RVRP` binary
//!    `EdgeServiceClient::create_sandbox` against the exact same live `ApiServer` +
//!    4-shard `MultiShardBackend` + `TenantRegistry` (`c=1`, `c=8` multi-conn, and
//!    `c=8` single-connection multiplexed, `N=2,000` creates/config, verifying
//!    `duplicates == 0` and `losses == 0`).

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::hint::black_box;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, CertificateKeySource, CertificateMaterial,
    DEFAULT_APPS_DOMAIN, DEFAULT_BATCH_WINDOW, DomainKind, DomainOwnership, ExposureMode,
    IngressDirectory, IngressLookupOutcome, IngressRemoteSigner, IngressSignError,
    IngressSignRateLimit, IngressSignRequest, IngressTarget, IngressTlsMode, MultiShardConfig,
    PLATFORM_WILDCARD_CERT_ID, PrivateKeyBytes, ShardEndpoint, SpecStore, TenantAliasDirectory,
    TenantQuotaMode, TenantRecord, TenantRegistry, TierQuota,
    build_tls13_server_cert_verify_payload, validate_tls13_server_cert_verify_payload,
};
use rvisor_infra_log::{LogServer, ShardLog, ShardLogConfig, SharedShardLog, SyncMode};
use rvisor_protocol::{JobId, JobTier, LeaderTerm};
use rvisor_rpc::edge::{
    CreateSandboxRequest, CreateSandboxResponse, EdgeServiceClient, JobTier as RpcJobTier,
    METHOD_CREATE_SANDBOX, PreemptionOutcome as RpcPreemptionOutcome,
};
use rvisor_rpc::{CallOptions, ClientConn, ClientConnectConfig, SyncClientConn};

const INGEST_WARMUP: usize = 200;
const INGEST_CREATES: usize = 4_000;

const EDGE_CMP_WARMUP: usize = 200;
const EDGE_CMP_CREATES: usize = 2_000;

const INGRESS_WARMUP: usize = 5_000;
const INGRESS_THROUGHPUT_OPS: usize = 100_000;
const INGRESS_LATENCY_SAMPLES: usize = 20_000;

const ALIAS_COUNT: usize = 10_000;
const ALIAS_TENANTS: u64 = 100;
const ALIAS_WARMUP: usize = 10_000;
const ALIAS_THROUGHPUT_OPS: usize = 200_000;
const ALIAS_LATENCY_SAMPLES: usize = 50_000;

const VALIDATE_WARMUP: usize = 20_000;
const VALIDATE_THROUGHPUT_OPS: usize = 1_000_000;
const VALIDATE_BATCH_SIZE: usize = 100;
const VALIDATE_BATCH_SAMPLES: usize = 10_000;

const AUTH_WARMUP: usize = 2_000;
const AUTH_THROUGHPUT_OPS: usize = 50_000;
const AUTH_LATENCY_SAMPLES: usize = 10_000;

const LIMITER_WARMUP: usize = 5_000;
const LIMITER_THROUGHPUT_OPS: usize = 200_000;
const LIMITER_LATENCY_SAMPLES: usize = 20_000;

const SIGN_HTTP_ROUTES: usize = 1_000;
const SIGN_HTTP_WARMUP: usize = 200;
const SIGN_HTTP_SAMPLES: usize = 4_000;

const BENCH_TENANT_ID: u64 = 1001;
const BENCH_SIGNER_TOKEN: &str = "bench-ingress-signer-token-v1-a9f3c7e1";

// ============================================================================
// RAII Isolation Guards & Statistics Helpers
// ============================================================================

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-api-bench-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create benchmark temp dir");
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

/// RAII harness owning an `ApiServer`, its backing `LogServer` shards, and temp WAL dir.
///
/// Field drop order ensures `api` shuts down before `shard_servers`, and all servers close
/// before `_temp_dir` removes WAL files on disk.
struct BenchIngestCluster {
    api: ApiServer,
    shard_servers: Vec<LogServer>,
    shard_logs: Vec<SharedShardLog>,
    _temp_dir: TempDirGuard,
    raw_key: String,
    bearer_header: String,
}

impl BenchIngestCluster {
    fn start(label: &str, shard_count: u16, batch_window: Duration) -> Self {
        Self::start_inner(
            TempDirGuard::new(label),
            shard_count,
            batch_window,
            false,
            None,
        )
    }

    fn start_with_rpc(label: &str, shard_count: u16, batch_window: Duration) -> Self {
        Self::start_inner(
            TempDirGuard::new(label),
            shard_count,
            batch_window,
            true,
            None,
        )
    }

    fn start_inner(
        temp_dir: TempDirGuard,
        shard_count: u16,
        batch_window: Duration,
        enable_rpc: bool,
        specs: Option<SpecStore>,
    ) -> Self {
        let mut shard_logs = Vec::with_capacity(usize::from(shard_count));
        let mut shard_servers = Vec::with_capacity(usize::from(shard_count));
        let mut endpoints = Vec::with_capacity(usize::from(shard_count));

        for sid in 0..shard_count {
            let shard_dir = temp_dir.path().join(format!("shard-{sid}"));
            fs::create_dir_all(&shard_dir).expect("create shard WAL dir");
            let mut cfg = ShardLogConfig::persistent(&shard_dir, sid, LeaderTerm(1));
            cfg.sync_mode = SyncMode::Buffered;
            let log = ShardLog::open_with_config(cfg).expect("open buffered WAL shard log");
            let shared = SharedShardLog::new(log);
            let srv = LogServer::bind("127.0.0.1:0", shared.clone()).expect("bind LogServer");
            endpoints.push(ShardEndpoint::single(sid, srv.local_addr()));
            shard_logs.push(shared);
            shard_servers.push(srv);
        }

        let ms_cfg = MultiShardConfig::new(endpoints).with_batch_window(batch_window);
        let tenants = TenantRegistry::new();
        let mut tenant = TenantRecord::new(
            BENCH_TENANT_ID,
            "bench-large-tenant",
            TenantQuotaMode::SplitAcrossShards,
        );
        tenant.on_demand = TierQuota::unlimited();
        tenant.spot = TierQuota::unlimited();
        // Enable both the global per-tenant bucket and the per-tier bucket so the atomic dual
        // token-bucket rate limiter runs on every create without falsely throttling.
        tenant.global_rate_limit = Some((u32::MAX, u32::MAX));
        tenants
            .create_tenant(tenant)
            .expect("register bench tenant");
        let issued = tenants
            .issue_api_key(BENCH_TENANT_ID, "bench-ingest")
            .expect("issue structured tenant API key");

        let mut api_cfg = ApiConfig::new(
            "127.0.0.1:0".parse().expect("parse loopback addr"),
            ApiBackend::MultiShard(ms_cfg),
        )
        .with_tenants(tenants);
        if enable_rpc {
            api_cfg = api_cfg.with_rpc_listen("127.0.0.1:0".parse().expect("parse rpc addr"));
        }
        if let Some(specs) = specs {
            api_cfg = api_cfg.with_spec_store(specs);
        }
        let api = ApiServer::start(api_cfg).expect("start ApiServer");

        Self {
            api,
            shard_servers,
            shard_logs,
            _temp_dir: temp_dir,
            bearer_header: format!("Bearer {}", issued.plaintext_key),
            raw_key: issued.plaintext_key,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.api.local_addr()
    }

    fn rpc_addr(&self) -> Option<SocketAddr> {
        self.api.rpc_addr()
    }

    fn committed_counts(&self) -> Vec<usize> {
        self.shard_logs
            .iter()
            .map(|s| s.list_jobs().len())
            .collect()
    }
}

impl Drop for BenchIngestCluster {
    fn drop(&mut self) {
        self.api.shutdown();
        for srv in &mut self.shard_servers {
            srv.shutdown();
        }
    }
}

struct LatencyNs {
    p50: f64,
    p95: f64,
    p99: f64,
    mean: f64,
}

fn summarize_ns(samples: &mut [u64]) -> LatencyNs {
    assert!(!samples.is_empty(), "empty sample set");
    samples.sort_unstable();
    let n = samples.len();
    let pct = |p: f64| -> f64 {
        let idx = (((n - 1) as f64) * p).round() as usize;
        samples[idx.min(n - 1)] as f64
    };
    let sum: u128 = samples.iter().map(|&v| u128::from(v)).sum();
    LatencyNs {
        p50: pct(0.50),
        p95: pct(0.95),
        p99: pct(0.99),
        mean: (sum as f64) / (n as f64),
    }
}

/// Persistent HTTP/1.1 keep-alive client with reusable scratch buffers to minimize
/// client-side allocation noise during loopback benchmarks.
struct KeepAliveHttpClient {
    reader: BufReader<TcpStream>,
    host_header: String,
    req_buf: Vec<u8>,
    line_buf: String,
    body_buf: Vec<u8>,
}

impl KeepAliveHttpClient {
    fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).expect("connect to ApiServer");
        stream.set_nodelay(true).expect("set TCP_NODELAY");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .expect("set write timeout");
        Self {
            reader: BufReader::with_capacity(8 * 1024, stream),
            host_header: addr.to_string(),
            req_buf: Vec::with_capacity(1024),
            line_buf: String::with_capacity(128),
            body_buf: Vec::with_capacity(1024),
        }
    }

    fn post_json(&mut self, path: &str, auth_header: &str, body: &str) -> (u16, &str) {
        self.req_buf.clear();
        let _ = write!(
            &mut self.req_buf,
            "POST {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: {auth_header}\r\nContent-Type: application/json\r\nAccept: application/json\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n{body}",
            self.host_header,
            body.len()
        );
        self.reader
            .get_mut()
            .write_all(&self.req_buf)
            .expect("write HTTP/1.1 request");

        self.line_buf.clear();
        let n = self
            .reader
            .read_line(&mut self.line_buf)
            .expect("read HTTP status line");
        assert!(n > 0, "unexpected EOF reading HTTP status line");
        let status = self
            .line_buf
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or_else(|| panic!("invalid status line: {:?}", self.line_buf));

        let mut content_length = 0usize;
        loop {
            self.line_buf.clear();
            let hn = self
                .reader
                .read_line(&mut self.line_buf)
                .expect("read HTTP header line");
            assert!(hn > 0, "unexpected EOF reading HTTP headers");
            let trimmed = self.line_buf.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                content_length = v.trim().parse::<usize>().expect("parse Content-Length");
            }
        }

        self.body_buf.resize(content_length, 0);
        self.reader
            .read_exact(&mut self.body_buf)
            .expect("read HTTP response body");
        let body_str = std::str::from_utf8(&self.body_buf).expect("UTF-8 response body");
        (status, body_str)
    }
}

fn extract_json_str<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let mut pat = String::with_capacity(key.len() + 4);
    pat.push('"');
    pat.push_str(key);
    pat.push_str("\":\"");
    let start = body.find(&pat)? + pat.len();
    let rest = &body[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn parse_job_id(s: &str) -> JobId {
    let (sh, sq) = s
        .split_once(':')
        .unwrap_or_else(|| panic!("invalid job_id string: {s:?}"));
    JobId::new(
        sh.parse().expect("parse shard id"),
        sq.parse().expect("parse job sequence"),
    )
}

#[inline]
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn build_probe_indices(len: usize, modulus: usize, seed: u64) -> Vec<usize> {
    let mut state = seed;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        out.push((splitmix64(&mut state) as usize) % modulus);
    }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn make_request_id_bytes(phase_tag: u64, client_idx: u64, seq: u64) -> [u8; 16] {
    let hi = (phase_tag << 48) ^ (client_idx << 32) ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let lo = seq.wrapping_add(1).wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ (client_idx << 16);
    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&hi.to_be_bytes());
    out[8..16].copy_from_slice(&lo.to_be_bytes());
    out
}

fn format_request_id_hex(phase_tag: u64, client_idx: u64, seq: u64, dst: &mut String) {
    let hi = (phase_tag << 48) ^ (client_idx << 32) ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let lo = seq.wrapping_add(1).wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ (client_idx << 16);
    dst.clear();
    let _ = write!(dst, "{hi:016x}{lo:016x}");
}

// ============================================================================
// Arm 1: Multi-Shard HTTP/1.1 Keep-Alive `POST /v1/sandboxes` Ingest
// ============================================================================

fn bench_arm1_ingest_config(
    shard_count: u16,
    clients: usize,
    batch_window: Duration,
    warmup: usize,
    total_creates: usize,
) {
    assert_eq!(total_creates % clients, 0);
    assert_eq!(warmup % clients, 0);

    let label = format!("s{shard_count}-c{clients}-bw{}us", batch_window.as_micros());
    let cluster = BenchIngestCluster::start(&label, shard_count, batch_window);
    let addr = cluster.addr();
    let auth = Arc::new(cluster.bearer_header.clone());

    let warmup_per_client = warmup / clients;
    let creates_per_client = total_creates / clients;
    let start_barrier = Arc::new(Barrier::new(clients + 1));

    let mut handles = Vec::with_capacity(clients);
    for cid in 0..clients {
        let auth_c = Arc::clone(&auth);
        let barrier_c = Arc::clone(&start_barrier);
        handles.push(thread::spawn(move || {
            let mut client = KeepAliveHttpClient::connect(addr);
            let mut req_hex = String::with_capacity(32);
            let mut body = String::with_capacity(128);

            let mut warmup_ids = Vec::with_capacity(warmup_per_client);
            for i in 0..warmup_per_client {
                format_request_id_hex(1, cid as u64, i as u64, &mut req_hex);
                body.clear();
                let _ = write!(
                    &mut body,
                    r#"{{"request_id":"{req_hex}","tier":"on-demand","memory_mib":256}}"#
                );
                let (status, resp_body) = client.post_json("/v1/sandboxes", &auth_c, &body);
                assert_eq!(status, 201, "warmup create failed ({status}): {resp_body}");
                let jid = parse_job_id(
                    extract_json_str(resp_body, "job_id").expect("warmup job_id in response"),
                );
                warmup_ids.push(jid);
            }

            barrier_c.wait();

            let mut latencies_ns = Vec::with_capacity(creates_per_client);
            let mut timed_ids = Vec::with_capacity(creates_per_client);
            for i in 0..creates_per_client {
                format_request_id_hex(2, cid as u64, i as u64, &mut req_hex);
                body.clear();
                let _ = write!(
                    &mut body,
                    r#"{{"request_id":"{req_hex}","tier":"on-demand","memory_mib":256}}"#
                );
                let t0 = Instant::now();
                let (status, resp_body) = client.post_json("/v1/sandboxes", &auth_c, &body);
                let elapsed_ns = t0.elapsed().as_nanos() as u64;
                assert_eq!(status, 201, "timed create failed ({status}): {resp_body}");
                let jid = parse_job_id(
                    extract_json_str(resp_body, "job_id").expect("timed job_id in response"),
                );
                black_box(jid);
                latencies_ns.push(elapsed_ns);
                timed_ids.push(jid);
            }

            // Close TCP socket explicitly before joining so ApiServer::shutdown() exits immediately.
            drop(client);
            (warmup_ids, timed_ids, latencies_ns)
        }));
    }

    start_barrier.wait();
    let wall_start = Instant::now();

    let mut all_latencies_ns = Vec::with_capacity(total_creates);
    let mut seen_ids = HashSet::with_capacity(warmup + total_creates);
    let mut total_returned = 0usize;
    for h in handles {
        let (w_ids, t_ids, lats) = h.join().expect("join ingest client thread");
        total_returned += w_ids.len() + t_ids.len();
        for id in w_ids {
            seen_ids.insert(id);
        }
        for id in t_ids {
            seen_ids.insert(id);
        }
        all_latencies_ns.extend_from_slice(&lats);
    }
    let wall_secs = wall_start.elapsed().as_secs_f64();

    let duplicates = total_returned.saturating_sub(seen_ids.len());
    let expected_total = warmup + total_creates;
    let shard_counts: Vec<usize> = cluster
        .shard_logs
        .iter()
        .map(|s| s.list_jobs().len())
        .collect();
    let committed_total: usize = shard_counts.iter().sum();
    let losses = expected_total.saturating_sub(committed_total);

    assert_eq!(duplicates, 0, "duplicate JobIds detected: {duplicates}");
    assert_eq!(losses, 0, "lost creates detected: {losses}");
    assert_eq!(
        committed_total, expected_total,
        "committed job count mismatch: got {committed_total}, expected {expected_total}"
    );
    if shard_count > 1 {
        assert!(
            shard_counts.iter().all(|&c| c > 0),
            "expected all {shard_count} shards to receive traffic, got {shard_counts:?}"
        );
    }

    let stats = summarize_ns(&mut all_latencies_ns);
    let creates_per_s = (total_creates as f64) / wall_secs;
    println!(
        "  shards={shard_count} c={clients:<2} bw={:>3}us (N={total_creates}): {:>9.1} creates/s | p50={:>7.2} us | p95={:>7.2} us | p99={:>7.2} us | mean={:>7.2} us | dups={duplicates} losses={losses} | dist={shard_counts:?}",
        batch_window.as_micros(),
        creates_per_s,
        stats.p50 / 1_000.0,
        stats.p95 / 1_000.0,
        stats.p99 / 1_000.0,
        stats.mean / 1_000.0,
    );
}

fn run_arm1_ingest() {
    println!(
        "\n[1] Multi-Shard HTTP/1.1 Keep-Alive POST /v1/sandboxes Ingest (N={INGEST_CREATES}, warmup={INGEST_WARMUP}, SplitAcrossShards + salted SHA-256 auth + dual token bucket + WAL Buffered)"
    );
    bench_arm1_ingest_config(1, 1, Duration::ZERO, INGEST_WARMUP, INGEST_CREATES);
    bench_arm1_ingest_config(4, 1, Duration::ZERO, INGEST_WARMUP, INGEST_CREATES);
    bench_arm1_ingest_config(1, 8, Duration::ZERO, INGEST_WARMUP, INGEST_CREATES);
    bench_arm1_ingest_config(4, 8, Duration::ZERO, INGEST_WARMUP, INGEST_CREATES);
    bench_arm1_ingest_config(1, 8, DEFAULT_BATCH_WINDOW, INGEST_WARMUP, INGEST_CREATES);
    bench_arm1_ingest_config(4, 8, DEFAULT_BATCH_WINDOW, INGEST_WARMUP, INGEST_CREATES);
}

// ============================================================================
// Arm 2: `IngressDirectory` SNI Lookup & `CertificateKeySource` Lookup
// ============================================================================

fn sample_cert_chain_pem() -> String {
    // Realistic ~1.28 KiB leaf certificate PEM payload so CertificateMaterial::clone()
    // reflects production copy cost.
    let body = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA0123456789abcdefABCD\n".repeat(19);
    format!("-----BEGIN CERTIFICATE-----\n{body}-----END CERTIFICATE-----\n")
}

fn sample_private_key_bytes() -> Vec<u8> {
    // Realistic 241-byte EC P-256 PKCS#8 PEM private key size.
    let body = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg0123456789abcdef\n".repeat(3);
    format!("-----BEGIN PRIVATE KEY-----\n{body}-----END PRIVATE KEY-----\n").into_bytes()
}

fn populate_ingress_routes(
    total_routes: usize,
) -> (
    IngressDirectory,
    CertificateKeySource,
    Vec<String>,
    Vec<String>,
) {
    let custom_count = total_routes / 2;
    let wildcard_count = total_routes - custom_count;
    let ingress = IngressDirectory::new(DEFAULT_APPS_DOMAIN).expect("create IngressDirectory");
    let certs = CertificateKeySource::new();
    let cert_pem = sample_cert_chain_pem();
    let key_bytes = sample_private_key_bytes();

    certs
        .store_wildcard_certificate(
            PLATFORM_WILDCARD_CERT_ID,
            DEFAULT_APPS_DOMAIN,
            cert_pem.clone(),
            PrivateKeyBytes::new(key_bytes.clone()),
            None,
        )
        .expect("store platform wildcard cert");

    let mut custom_hosts = Vec::with_capacity(custom_count);
    for i in 0..custom_count {
        let tid = ((i % 100) + 1) as u64;
        let cert_id = (i as u64) + 10;
        let host = format!("app-{i:05}.t{tid}.example.com");
        let reg = ingress
            .register_custom_domain(tid, &host)
            .expect("register custom domain");
        let DomainOwnership::PendingOwnership { txt_token } = reg.ownership else {
            panic!("expected PendingOwnership");
        };
        ingress
            .verify_custom_domain(tid, true, &host, &txt_token)
            .expect("verify custom domain");
        certs
            .store_verified_custom_cert(
                &ingress,
                tid,
                cert_id,
                &host,
                cert_pem.clone(),
                PrivateKeyBytes::new(key_bytes.clone()),
                None,
            )
            .expect("store custom leaf cert");
        ingress
            .upsert_route(
                tid,
                true,
                &host,
                ExposureMode::DedicatedUrl,
                IngressTarget::SingleJob {
                    job_id: JobId::new((i % 4) as u16, (i as u64) + 1),
                    network_id: 10_000 + tid,
                    port: 8443,
                    tls_mode: IngressTlsMode::Terminate,
                    auth_mode: Default::default(),
                },
                Some(cert_id),
            )
            .expect("upsert custom route");
        custom_hosts.push(host);
    }

    let mut wildcard_hosts = Vec::with_capacity(wildcard_count);
    for i in 0..wildcard_count {
        let tid = ((i % 100) + 1) as u64;
        let host = format!("svc-{i:05}.{DEFAULT_APPS_DOMAIN}");
        ingress
            .upsert_route(
                tid,
                true,
                &host,
                ExposureMode::SharedProxy,
                IngressTarget::SingleJob {
                    job_id: JobId::new((i % 4) as u16, (custom_count + i + 1) as u64),
                    network_id: 10_000 + tid,
                    port: 8443,
                    tls_mode: IngressTlsMode::Terminate,
                    auth_mode: Default::default(),
                },
                None,
            )
            .expect("upsert wildcard route");
        wildcard_hosts.push(host);
    }

    (ingress, certs, custom_hosts, wildcard_hosts)
}

fn bench_ingress_case<F>(label: &str, hosts: &[String], seed: u64, mut op: F)
where
    F: FnMut(&str) -> u64,
{
    let warm_idx = build_probe_indices(INGRESS_WARMUP, hosts.len(), seed);
    let thru_idx = build_probe_indices(
        INGRESS_THROUGHPUT_OPS,
        hosts.len(),
        seed ^ 0x1111_2222_3333_4444,
    );
    let lat_idx = build_probe_indices(
        INGRESS_LATENCY_SAMPLES,
        hosts.len(),
        seed ^ 0x5555_6666_7777_8888,
    );

    for &i in &warm_idx {
        black_box(op(&hosts[i]));
    }

    let t_start = Instant::now();
    let mut acc = 0u64;
    for &i in &thru_idx {
        acc = acc.wrapping_add(op(&hosts[i]));
    }
    let thru_elapsed = t_start.elapsed();
    black_box(acc);

    let mut samples_ns = Vec::with_capacity(INGRESS_LATENCY_SAMPLES);
    for &i in &lat_idx {
        let t0 = Instant::now();
        let val = op(&hosts[i]);
        let ns = t0.elapsed().as_nanos() as u64;
        black_box(val);
        samples_ns.push(ns);
    }

    let stats = summarize_ns(&mut samples_ns);
    let ops_per_s = (INGRESS_THROUGHPUT_OPS as f64) / thru_elapsed.as_secs_f64();
    let tight_mean_ns = (thru_elapsed.as_nanos() as f64) / (INGRESS_THROUGHPUT_OPS as f64);
    println!(
        "  {label:<38}: p50={:>7.1} ns | p95={:>7.1} ns | p99={:>7.1} ns | mean={:>6.1} ns | {:>10.1} ops/s",
        stats.p50, stats.p95, stats.p99, tight_mean_ns, ops_per_s
    );
}

fn run_arm2_ingress_directory() {
    let cert_len = sample_cert_chain_pem().len();
    let key_len = sample_private_key_bytes().len();
    println!(
        "\n[2] IngressDirectory SNI Lookup & CertificateKeySource Lookup (warmup={INGRESS_WARMUP}, thru={INGRESS_THROUGHPUT_OPS}, lat={INGRESS_LATENCY_SAMPLES}, cert={cert_len}B, key={key_len}B)"
    );

    for routes in [1_000usize, 10_000usize] {
        let (ingress, certs, custom_hosts, wildcard_hosts) = populate_ingress_routes(routes);

        bench_ingress_case(
            &format!("R={routes:<5} custom   lookup"),
            &custom_hosts,
            0xA100 + routes as u64,
            |host| match ingress.lookup(host) {
                IngressLookupOutcome::Resolved(rec) => {
                    debug_assert_eq!(rec.domain_kind, DomainKind::Custom);
                    rec.cert_id
                }
                other => panic!("expected Resolved custom route for {host}, got {other:?}"),
            },
        );

        bench_ingress_case(
            &format!("R={routes:<5} custom   fetch_for_sni_signer"),
            &custom_hosts,
            0xA200 + routes as u64,
            |host| {
                let mat = certs
                    .fetch_for_sni_signer(true, &ingress, host)
                    .expect("fetch custom cert for SNI signer");
                debug_assert!(!mat.is_wildcard);
                (mat.cert_id ^ mat.private_key.as_bytes().len() as u64)
                    .wrapping_add(mat.cert_chain_pem.len() as u64)
            },
        );

        bench_ingress_case(
            &format!("R={routes:<5} wildcard lookup"),
            &wildcard_hosts,
            0xB100 + routes as u64,
            |host| match ingress.lookup(host) {
                IngressLookupOutcome::Resolved(rec) => {
                    debug_assert_eq!(rec.domain_kind, DomainKind::PlatformWildcard);
                    rec.cert_id
                }
                other => panic!("expected Resolved wildcard route for {host}, got {other:?}"),
            },
        );

        bench_ingress_case(
            &format!("R={routes:<5} wildcard fetch_for_sni_signer"),
            &wildcard_hosts,
            0xB200 + routes as u64,
            |host| {
                let mat = certs
                    .fetch_for_sni_signer(true, &ingress, host)
                    .expect("fetch wildcard cert for SNI signer");
                debug_assert!(mat.is_wildcard);
                (mat.cert_id ^ mat.private_key.as_bytes().len() as u64)
                    .wrapping_add(mat.cert_chain_pem.len() as u64)
            },
        );
    }
}

// ============================================================================
// Arm 3: `TenantAliasDirectory::lookup_by_network_owner` (`A=10,000` aliases)
// ============================================================================

fn run_arm3_alias_directory() {
    println!(
        "\n[3] TenantAliasDirectory::lookup_by_network_owner (A={ALIAS_COUNT} aliases across {ALIAS_TENANTS} tenants, warmup={ALIAS_WARMUP}, thru={ALIAS_THROUGHPUT_OPS}, lat={ALIAS_LATENCY_SAMPLES})"
    );

    let dir = TenantAliasDirectory::new();
    let per_tenant = ALIAS_COUNT / (ALIAS_TENANTS as usize);
    let mut probes: Vec<(u64, String, u64, JobId)> = Vec::with_capacity(ALIAS_COUNT);

    let mut seq = 1u64;
    for tid in 1..=ALIAS_TENANTS {
        let net_id = 10_000 + tid;
        for j in 0..per_tenant {
            let alias = format!("svc-{j:03}");
            let job_id = JobId::new((tid % 4) as u16, seq);
            seq += 1;
            dir.set(tid, net_id, &alias, job_id)
                .expect("insert alias binding");
            probes.push((net_id, alias, tid, job_id));
        }
    }
    assert_eq!(probes.len(), ALIAS_COUNT);

    let warm_idx = build_probe_indices(ALIAS_WARMUP, probes.len(), 0xC100);
    let thru_idx = build_probe_indices(ALIAS_THROUGHPUT_OPS, probes.len(), 0xC200);
    let lat_idx = build_probe_indices(ALIAS_LATENCY_SAMPLES, probes.len(), 0xC300);

    // Hit path
    for &i in &warm_idx {
        let (net_id, ref alias, expected_tid, expected_jid) = probes[i];
        let hit = dir
            .lookup_by_network_owner(net_id, alias)
            .expect("alias hit");
        assert_eq!(hit, (expected_tid, expected_jid));
        black_box(hit);
    }

    let t_start = Instant::now();
    let mut acc = 0u64;
    for &i in &thru_idx {
        let (net_id, ref alias, _, _) = probes[i];
        if let Some((tid, jid)) = dir.lookup_by_network_owner(net_id, alias) {
            acc = acc.wrapping_add(tid ^ jid.sequence);
        }
    }
    let hit_elapsed = t_start.elapsed();
    black_box(acc);

    let mut hit_samples_ns = Vec::with_capacity(ALIAS_LATENCY_SAMPLES);
    for &i in &lat_idx {
        let (net_id, ref alias, expected_tid, expected_jid) = probes[i];
        let t0 = Instant::now();
        let res = dir.lookup_by_network_owner(net_id, alias);
        let ns = t0.elapsed().as_nanos() as u64;
        debug_assert_eq!(res, Some((expected_tid, expected_jid)));
        black_box(res);
        hit_samples_ns.push(ns);
    }
    let hit_stats = summarize_ns(&mut hit_samples_ns);
    let hit_ops = (ALIAS_THROUGHPUT_OPS as f64) / hit_elapsed.as_secs_f64();
    let hit_mean_ns = (hit_elapsed.as_nanos() as f64) / (ALIAS_THROUGHPUT_OPS as f64);
    println!(
        "  A={ALIAS_COUNT} hit  lookup_by_network_owner : p50={:>7.1} ns | p95={:>7.1} ns | p99={:>7.1} ns | mean={:>6.1} ns | {:>10.1} ops/s",
        hit_stats.p50, hit_stats.p95, hit_stats.p99, hit_mean_ns, hit_ops
    );

    // Miss path
    let miss_alias = "nonexistent-svc";
    for &i in &warm_idx {
        let net_id = probes[i].0;
        assert!(dir.lookup_by_network_owner(net_id, miss_alias).is_none());
    }

    let m_start = Instant::now();
    let mut misses = 0u64;
    for &i in &thru_idx {
        let net_id = probes[i].0;
        if dir.lookup_by_network_owner(net_id, miss_alias).is_none() {
            misses += 1;
        }
    }
    let miss_elapsed = m_start.elapsed();
    assert_eq!(misses, ALIAS_THROUGHPUT_OPS as u64);
    black_box(misses);

    let mut miss_samples_ns = Vec::with_capacity(ALIAS_LATENCY_SAMPLES);
    for &i in &lat_idx {
        let net_id = probes[i].0;
        let t0 = Instant::now();
        let res = dir.lookup_by_network_owner(net_id, miss_alias);
        let ns = t0.elapsed().as_nanos() as u64;
        debug_assert!(res.is_none());
        black_box(res);
        miss_samples_ns.push(ns);
    }
    let miss_stats = summarize_ns(&mut miss_samples_ns);
    let miss_ops = (ALIAS_THROUGHPUT_OPS as f64) / miss_elapsed.as_secs_f64();
    let miss_mean_ns = (miss_elapsed.as_nanos() as f64) / (ALIAS_THROUGHPUT_OPS as f64);
    println!(
        "  A={ALIAS_COUNT} miss lookup_by_network_owner : p50={:>7.1} ns | p95={:>7.1} ns | p99={:>7.1} ns | mean={:>6.1} ns | {:>10.1} ops/s",
        miss_stats.p50, miss_stats.p95, miss_stats.p99, miss_mean_ns, miss_ops
    );
}

// ============================================================================
// Arm 4: Internal Signer Hot Path
// ============================================================================

struct FastMockRemoteSigner {
    calls: AtomicU64,
}

impl FastMockRemoteSigner {
    fn new() -> Self {
        Self {
            calls: AtomicU64::new(0),
        }
    }

    fn calls(&self) -> u64 {
        self.calls.load(Ordering::Relaxed)
    }
}

impl IngressRemoteSigner for FastMockRemoteSigner {
    fn sign(
        &self,
        request: &IngressSignRequest,
        material: &CertificateMaterial,
    ) -> Result<Vec<u8>, IngressSignError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let mut sig = vec![0x5Au8; 64];
        sig[0] = (material.cert_id & 0xFF) as u8;
        sig[1] = request.payload[request.payload.len() - 1];
        Ok(sig)
    }
}

fn bench_validate_payload(label: &str, payload: &[u8], expect_ok: bool) {
    for _ in 0..VALIDATE_WARMUP {
        let res = validate_tls13_server_cert_verify_payload(black_box(payload));
        assert_eq!(res.is_ok(), expect_ok);
        black_box(res.is_ok());
    }

    let t_start = Instant::now();
    let mut count = 0u64;
    for _ in 0..VALIDATE_THROUGHPUT_OPS {
        if validate_tls13_server_cert_verify_payload(black_box(payload)).is_ok() == expect_ok {
            count += 1;
        }
    }
    let thru_elapsed = t_start.elapsed();
    assert_eq!(count, VALIDATE_THROUGHPUT_OPS as u64);

    // Measure batched samples (100 ops/sample) so `Instant::now()` resolution does not mask
    // single-digit nanosecond validation latency.
    let mut batch_per_op_ns = Vec::with_capacity(VALIDATE_BATCH_SAMPLES);
    for _ in 0..VALIDATE_BATCH_SAMPLES {
        let t0 = Instant::now();
        let mut ok_batch = 0u32;
        for _ in 0..VALIDATE_BATCH_SIZE {
            if validate_tls13_server_cert_verify_payload(black_box(payload)).is_ok() == expect_ok {
                ok_batch += 1;
            }
        }
        let elapsed_ns = t0.elapsed().as_nanos() as u64;
        black_box(ok_batch);
        batch_per_op_ns.push(elapsed_ns);
    }
    let stats = summarize_ns(&mut batch_per_op_ns);
    let scale = VALIDATE_BATCH_SIZE as f64;
    let ops_per_s = (VALIDATE_THROUGHPUT_OPS as f64) / thru_elapsed.as_secs_f64();
    let mean_ns = (thru_elapsed.as_nanos() as f64) / (VALIDATE_THROUGHPUT_OPS as f64);
    println!(
        "  {label:<40}: p50={:>6.2} ns | p99={:>6.2} ns | mean={:>6.2} ns | {:>12.1} ops/s  (B={VALIDATE_BATCH_SIZE}/sample)",
        stats.p50 / scale,
        stats.p99 / scale,
        mean_ns,
        ops_per_s
    );
}

fn bench_in_process_signer_primitives() {
    let sha256_payload =
        build_tls13_server_cert_verify_payload(&[0xAA; 32]).expect("build SHA-256 payload");
    let sha384_payload =
        build_tls13_server_cert_verify_payload(&[0xBB; 48]).expect("build SHA-384 payload");
    let mut oracle_client_ctx = Vec::with_capacity(130);
    oracle_client_ctx.extend_from_slice(&[0x20; 64]);
    oracle_client_ctx.extend_from_slice(b"TLS 1.3, client CertificateVerify\0");
    oracle_client_ctx.extend_from_slice(&[0xCC; 32]);

    bench_validate_payload(
        "validate_tls13_cert_verify (SHA-256 ok)",
        &sha256_payload,
        true,
    );
    bench_validate_payload(
        "validate_tls13_cert_verify (SHA-384 ok)",
        &sha384_payload,
        true,
    );
    bench_validate_payload(
        "validate_tls13_cert_verify (oracle err)",
        &oracle_client_ctx,
        false,
    );

    // Measure salted 16-round SHA-256 bearer auth + atomic dual TokenBucket limiter in-process
    // using the public TenantRegistry surface (same SHA-256 & TokenBucket engines used by
    // ingress_signer_token and SignRateLimiter inside ApiServer).
    let tenants = TenantRegistry::new();
    let mut rec = TenantRecord::new(
        BENCH_TENANT_ID,
        "bench-signer-tenant",
        TenantQuotaMode::HomeShard,
    );
    rec.on_demand = TierQuota::unlimited();
    rec.spot = TierQuota::unlimited();
    rec.global_rate_limit = Some((u32::MAX, u32::MAX));
    tenants.create_tenant(rec).expect("create tenant");
    let key = tenants
        .issue_api_key(BENCH_TENANT_ID, "auth-bench")
        .expect("issue key")
        .plaintext_key;

    // Salted SHA-256 constant-time verification
    for _ in 0..AUTH_WARMUP {
        assert_eq!(
            tenants.authenticate_token(black_box(&key)),
            Some(BENCH_TENANT_ID)
        );
    }
    let auth_start = Instant::now();
    let mut auth_hits = 0u64;
    for _ in 0..AUTH_THROUGHPUT_OPS {
        if tenants.authenticate_token(black_box(&key)) == Some(BENCH_TENANT_ID) {
            auth_hits += 1;
        }
    }
    let auth_elapsed = auth_start.elapsed();
    assert_eq!(auth_hits, AUTH_THROUGHPUT_OPS as u64);

    let mut auth_samples_ns = Vec::with_capacity(AUTH_LATENCY_SAMPLES);
    for _ in 0..AUTH_LATENCY_SAMPLES {
        let t0 = Instant::now();
        let tid = tenants.authenticate_token(black_box(&key));
        let ns = t0.elapsed().as_nanos() as u64;
        debug_assert_eq!(tid, Some(BENCH_TENANT_ID));
        black_box(tid);
        auth_samples_ns.push(ns);
    }
    let auth_stats = summarize_ns(&mut auth_samples_ns);
    let auth_ops = (AUTH_THROUGHPUT_OPS as f64) / auth_elapsed.as_secs_f64();
    let auth_mean = (auth_elapsed.as_nanos() as f64) / (AUTH_THROUGHPUT_OPS as f64);
    println!(
        "  {:<40}: p50={:>6.1} ns | p99={:>6.1} ns | mean={:>6.1} ns | {:>12.1} ops/s",
        "salted SHA-256 authenticate_token (16r)",
        auth_stats.p50,
        auth_stats.p99,
        auth_mean,
        auth_ops
    );

    // Pre-mark shard 0 reconciled so the hot path exercises pure atomic dual TokenBucket + quota reserve/drop.
    tenants.reconcile_shard(0, &[], 1_700_000_000_000, |_| None);
    let now_ms = 1_700_000_000_000u64;
    let deadline_ms = now_ms + 300_000;
    for i in 0..LIMITER_WARMUP {
        let mut req_id = [0u8; 16];
        req_id[..8].copy_from_slice(&(i as u64).to_le_bytes());
        let res = tenants
            .try_reserve_create(
                BENCH_TENANT_ID,
                0,
                req_id,
                JobTier::OnDemand,
                256,
                deadline_ms,
                1,
                now_ms,
                || None,
                |_| None,
            )
            .expect("warmup reserve");
        drop(black_box(res));
    }

    let lim_start = Instant::now();
    for i in 0..LIMITER_THROUGHPUT_OPS {
        let mut req_id = [0u8; 16];
        req_id[..8].copy_from_slice(&(i as u64).to_le_bytes());
        req_id[8] = 1;
        let res = tenants
            .try_reserve_create(
                BENCH_TENANT_ID,
                0,
                req_id,
                JobTier::OnDemand,
                256,
                deadline_ms,
                1,
                now_ms,
                || None,
                |_| None,
            )
            .expect("timed reserve");
        drop(black_box(res));
    }
    let lim_elapsed = lim_start.elapsed();

    let mut lim_samples_ns = Vec::with_capacity(LIMITER_LATENCY_SAMPLES);
    for i in 0..LIMITER_LATENCY_SAMPLES {
        let mut req_id = [0u8; 16];
        req_id[..8].copy_from_slice(&(i as u64).to_le_bytes());
        req_id[8] = 2;
        let t0 = Instant::now();
        let res = tenants
            .try_reserve_create(
                BENCH_TENANT_ID,
                0,
                req_id,
                JobTier::OnDemand,
                256,
                deadline_ms,
                1,
                now_ms,
                || None,
                |_| None,
            )
            .expect("latency reserve");
        drop(res);
        let ns = t0.elapsed().as_nanos() as u64;
        lim_samples_ns.push(ns);
    }
    let lim_stats = summarize_ns(&mut lim_samples_ns);
    let lim_ops = (LIMITER_THROUGHPUT_OPS as f64) / lim_elapsed.as_secs_f64();
    let lim_mean = (lim_elapsed.as_nanos() as f64) / (LIMITER_THROUGHPUT_OPS as f64);
    println!(
        "  {:<40}: p50={:>6.1} ns | p99={:>6.1} ns | mean={:>6.1} ns | {:>12.1} ops/s",
        "dual TokenBucket try_reserve_create+drop", lim_stats.p50, lim_stats.p99, lim_mean, lim_ops
    );
}

fn bench_live_http_sign(clients: usize) {
    assert_eq!(SIGN_HTTP_SAMPLES % clients, 0);
    assert_eq!(SIGN_HTTP_WARMUP % clients, 0);

    let (ingress, certs, custom_hosts, _) = populate_ingress_routes(SIGN_HTTP_ROUTES);
    let target_host = custom_hosts[custom_hosts.len() / 2].clone();
    let target_idx = custom_hosts.len() / 2;
    let target_tid = ((target_idx % 100) + 1) as u64;
    let target_cert_id = (target_idx as u64) + 10;

    let signer = Arc::new(FastMockRemoteSigner::new());
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().expect("parse loopback addr"),
        ApiBackend::EmbeddedLog(shared_log),
    )
    .with_ingress_signer_token(Some(BENCH_SIGNER_TOKEN.to_owned()))
    .with_ingress(ingress)
    .with_certs(certs)
    .with_ingress_remote_signer(Arc::clone(&signer) as Arc<dyn IngressRemoteSigner>)
    .with_ingress_sign_rate_limit(IngressSignRateLimit::unlimited());

    let mut api = ApiServer::start(api_cfg).expect("start signer ApiServer");
    let addr = api.local_addr();

    let payload = build_tls13_server_cert_verify_payload(&[0xD4; 32]).expect("build payload");
    let payload_b64 = base64_encode(&payload);
    let req_body = Arc::new(format!(
        r#"{{"hostname":"{target_host}","tenant_id":{target_tid},"cert_id":{target_cert_id},"scheme":"ed25519","payload_b64":"{payload_b64}"}}"#
    ));
    let auth_header = Arc::new(format!("Bearer {BENCH_SIGNER_TOKEN}"));

    let warmup_per_client = SIGN_HTTP_WARMUP / clients;
    let samples_per_client = SIGN_HTTP_SAMPLES / clients;
    let start_barrier = Arc::new(Barrier::new(clients + 1));

    let mut handles = Vec::with_capacity(clients);
    for _ in 0..clients {
        let body_c = Arc::clone(&req_body);
        let auth_c = Arc::clone(&auth_header);
        let barrier_c = Arc::clone(&start_barrier);
        handles.push(thread::spawn(move || {
            let mut client = KeepAliveHttpClient::connect(addr);
            for _ in 0..warmup_per_client {
                let (status, resp_body) =
                    client.post_json("/v1/internal/ingress/sign", &auth_c, &body_c);
                assert_eq!(status, 200, "warmup sign failed ({status}): {resp_body}");
                assert!(extract_json_str(resp_body, "signature_b64").is_some());
            }

            barrier_c.wait();

            let mut lats = Vec::with_capacity(samples_per_client);
            for _ in 0..samples_per_client {
                let t0 = Instant::now();
                let (status, resp_body) =
                    client.post_json("/v1/internal/ingress/sign", &auth_c, &body_c);
                let ns = t0.elapsed().as_nanos() as u64;
                assert_eq!(status, 200, "timed sign failed ({status}): {resp_body}");
                let sig = extract_json_str(resp_body, "signature_b64")
                    .expect("signature_b64 in sign response");
                black_box(sig.len());
                lats.push(ns);
            }

            drop(client);
            lats
        }));
    }

    start_barrier.wait();
    let wall_start = Instant::now();

    let mut all_lats = Vec::with_capacity(SIGN_HTTP_SAMPLES);
    for h in handles {
        all_lats.extend_from_slice(&h.join().expect("join sign client thread"));
    }
    let wall_secs = wall_start.elapsed().as_secs_f64();

    api.shutdown();

    let expected_calls = (SIGN_HTTP_WARMUP + SIGN_HTTP_SAMPLES) as u64;
    assert_eq!(
        signer.calls(),
        expected_calls,
        "remote signer call count mismatch"
    );

    let stats = summarize_ns(&mut all_lats);
    let signs_per_s = (SIGN_HTTP_SAMPLES as f64) / wall_secs;
    println!(
        "  HTTP POST /v1/internal/ingress/sign c={clients:<2} (N={SIGN_HTTP_SAMPLES}, R={SIGN_HTTP_ROUTES}): {:>9.1} signs/s | p50={:>7.2} us | p95={:>7.2} us | p99={:>7.2} us | mean={:>7.2} us",
        signs_per_s,
        stats.p50 / 1_000.0,
        stats.p95 / 1_000.0,
        stats.p99 / 1_000.0,
        stats.mean / 1_000.0,
    );
}

fn run_arm4_internal_signer() {
    println!(
        "\n[4] Internal Signer Hot Path (in-process RFC 8446 validator + auth/limiter primitives + live HTTP/1.1 keep-alive POST /v1/internal/ingress/sign)"
    );
    bench_in_process_signer_primitives();
    bench_live_http_sign(1);
    bench_live_http_sign(8);
}

// ============================================================================
// Arm 5: Same-Run HTTP/1.1 Keep-Alive JSON vs RVRP Binary Edge Comparator
// ============================================================================

fn bench_edge_http_on_cluster(
    cluster: &BenchIngestCluster,
    label: &str,
    phase_base: u64,
    clients: usize,
    warmup: usize,
    total_creates: usize,
) {
    assert_eq!(total_creates % clients, 0);
    assert_eq!(warmup % clients, 0);

    let prev_counts = cluster.committed_counts();
    let prev_total: usize = prev_counts.iter().sum();

    let addr = cluster.addr();
    let auth = Arc::new(cluster.bearer_header.clone());
    let warmup_per_client = warmup / clients;
    let creates_per_client = total_creates / clients;
    let start_barrier = Arc::new(Barrier::new(clients + 1));

    let mut handles = Vec::with_capacity(clients);
    for cid in 0..clients {
        let auth_c = Arc::clone(&auth);
        let barrier_c = Arc::clone(&start_barrier);
        handles.push(thread::spawn(move || {
            let mut client = KeepAliveHttpClient::connect(addr);
            let mut req_hex = String::with_capacity(32);
            let mut body = String::with_capacity(128);

            let mut warmup_ids = Vec::with_capacity(warmup_per_client);
            for i in 0..warmup_per_client {
                format_request_id_hex(phase_base, cid as u64, i as u64, &mut req_hex);
                body.clear();
                let _ = write!(
                    &mut body,
                    r#"{{"request_id":"{req_hex}","tier":"on-demand","memory_mib":256}}"#
                );
                let (status, resp_body) = client.post_json("/v1/sandboxes", &auth_c, &body);
                assert_eq!(
                    status, 201,
                    "HTTP warmup create failed ({status}): {resp_body}"
                );
                let jid =
                    parse_job_id(extract_json_str(resp_body, "job_id").expect("warmup job_id"));
                warmup_ids.push(jid);
            }

            barrier_c.wait();

            let mut lats = Vec::with_capacity(creates_per_client);
            let mut timed_ids = Vec::with_capacity(creates_per_client);
            for i in 0..creates_per_client {
                format_request_id_hex(phase_base + 1, cid as u64, i as u64, &mut req_hex);
                body.clear();
                let _ = write!(
                    &mut body,
                    r#"{{"request_id":"{req_hex}","tier":"on-demand","memory_mib":256}}"#
                );
                let t0 = Instant::now();
                let (status, resp_body) = client.post_json("/v1/sandboxes", &auth_c, &body);
                let ns = t0.elapsed().as_nanos() as u64;
                assert_eq!(
                    status, 201,
                    "HTTP timed create failed ({status}): {resp_body}"
                );
                let jid =
                    parse_job_id(extract_json_str(resp_body, "job_id").expect("timed job_id"));
                black_box(jid);
                lats.push(ns);
                timed_ids.push(jid);
            }

            drop(client);
            (warmup_ids, timed_ids, lats)
        }));
    }

    start_barrier.wait();
    let wall_start = Instant::now();

    let mut all_lats = Vec::with_capacity(total_creates);
    let mut seen_ids = HashSet::with_capacity(warmup + total_creates);
    let mut total_returned = 0usize;
    for h in handles {
        let (w_ids, t_ids, lats) = h.join().expect("join HTTP edge comparator thread");
        total_returned += w_ids.len() + t_ids.len();
        for id in w_ids {
            seen_ids.insert(id);
        }
        for id in t_ids {
            seen_ids.insert(id);
        }
        all_lats.extend_from_slice(&lats);
    }
    let wall_secs = wall_start.elapsed().as_secs_f64();

    let post_counts = cluster.committed_counts();
    let post_total: usize = post_counts.iter().sum();
    let delta_counts: Vec<usize> = post_counts
        .iter()
        .zip(prev_counts.iter())
        .map(|(&a, &b)| a - b)
        .collect();
    let expected = warmup + total_creates;
    let duplicates = total_returned.saturating_sub(seen_ids.len());
    let losses = expected.saturating_sub(post_total.saturating_sub(prev_total));
    assert_eq!(duplicates, 0, "HTTP duplicates: {duplicates}");
    assert_eq!(losses, 0, "HTTP losses: {losses}");
    assert_eq!(post_total - prev_total, expected);

    let stats = summarize_ns(&mut all_lats);
    let creates_per_s = (total_creates as f64) / wall_secs;
    println!(
        "  {label:<32} (N={total_creates}): {:>9.1} creates/s | p50={:>7.2} us | p95={:>7.2} us | p99={:>7.2} us | mean={:>7.2} us | dups={duplicates} losses={losses} | dist={delta_counts:?}",
        creates_per_s,
        stats.p50 / 1_000.0,
        stats.p95 / 1_000.0,
        stats.p99 / 1_000.0,
        stats.mean / 1_000.0,
    );
}

fn bench_edge_rvrp_on_cluster(
    cluster: &BenchIngestCluster,
    label: &str,
    phase_base: u64,
    clients: usize,
    shared_single_conn: bool,
    warmup: usize,
    total_creates: usize,
) {
    assert_eq!(total_creates % clients, 0);
    assert_eq!(warmup % clients, 0);

    let prev_counts = cluster.committed_counts();
    let prev_total: usize = prev_counts.iter().sum();

    let rpc_addr = cluster.rpc_addr().expect("RVRP listener enabled");
    let raw_key = Arc::new(cluster.raw_key.clone());
    let warmup_per_client = warmup / clients;
    let creates_per_client = total_creates / clients;
    let start_barrier = Arc::new(Barrier::new(clients + 1));

    let shared_client = if shared_single_conn {
        let conn = ClientConn::connect(rpc_addr, ClientConnectConfig::default())
            .expect("connect shared RVRP conn");
        Some(Arc::new(EdgeServiceClient::new(conn)))
    } else {
        None
    };

    let mut handles = Vec::with_capacity(clients);
    for cid in 0..clients {
        let key_c = Arc::clone(&raw_key);
        let barrier_c = Arc::clone(&start_barrier);
        let shared_c = shared_client.clone();
        handles.push(thread::spawn(move || {
            let client = match shared_c {
                Some(sc) => sc,
                None => {
                    let conn = ClientConn::connect(rpc_addr, ClientConnectConfig::default())
                        .expect("connect RVRP conn");
                    Arc::new(EdgeServiceClient::new(conn))
                }
            };
            let opts =
                CallOptions::with_auth(key_c.as_str()).with_deadline(Duration::from_secs(10));
            let mut req = CreateSandboxRequest {
                request_id: [0u8; 16],
                spec_digest: [0u8; 32],
                image_digest: [0u8; 32],
                tier: RpcJobTier::OnDemand,
                preemption: RpcPreemptionOutcome::Move,
                wait_ready: false,
                cpu_millis: 1000,
                memory_mib: 256,
                name: String::new(),
            };

            let mut warmup_ids = Vec::with_capacity(warmup_per_client);
            for i in 0..warmup_per_client {
                req.request_id = make_request_id_bytes(phase_base, cid as u64, i as u64);
                let resp = client
                    .create_sandbox(&req, &opts)
                    .expect("RVRP warmup create");
                assert!(!resp.deduplicated, "unexpected warmup dedup");
                warmup_ids.push(JobId::new(resp.job_shard, resp.job_seq));
            }

            barrier_c.wait();

            let mut lats = Vec::with_capacity(creates_per_client);
            let mut timed_ids = Vec::with_capacity(creates_per_client);
            for i in 0..creates_per_client {
                req.request_id = make_request_id_bytes(phase_base + 1, cid as u64, i as u64);
                let t0 = Instant::now();
                let resp = client
                    .create_sandbox(&req, &opts)
                    .expect("RVRP timed create");
                let ns = t0.elapsed().as_nanos() as u64;
                assert!(!resp.deduplicated, "unexpected timed dedup");
                let jid = JobId::new(resp.job_shard, resp.job_seq);
                black_box(jid);
                lats.push(ns);
                timed_ids.push(jid);
            }

            drop(client);
            (warmup_ids, timed_ids, lats)
        }));
    }

    start_barrier.wait();
    let wall_start = Instant::now();

    let mut all_lats = Vec::with_capacity(total_creates);
    let mut seen_ids = HashSet::with_capacity(warmup + total_creates);
    let mut total_returned = 0usize;
    for h in handles {
        let (w_ids, t_ids, lats) = h.join().expect("join RVRP edge comparator thread");
        total_returned += w_ids.len() + t_ids.len();
        for id in w_ids {
            seen_ids.insert(id);
        }
        for id in t_ids {
            seen_ids.insert(id);
        }
        all_lats.extend_from_slice(&lats);
    }
    let wall_secs = wall_start.elapsed().as_secs_f64();
    drop(shared_client);

    let post_counts = cluster.committed_counts();
    let post_total: usize = post_counts.iter().sum();
    let delta_counts: Vec<usize> = post_counts
        .iter()
        .zip(prev_counts.iter())
        .map(|(&a, &b)| a - b)
        .collect();
    let expected = warmup + total_creates;
    let duplicates = total_returned.saturating_sub(seen_ids.len());
    let losses = expected.saturating_sub(post_total.saturating_sub(prev_total));
    assert_eq!(duplicates, 0, "RVRP duplicates: {duplicates}");
    assert_eq!(losses, 0, "RVRP losses: {losses}");
    assert_eq!(post_total - prev_total, expected);

    let stats = summarize_ns(&mut all_lats);
    let creates_per_s = (total_creates as f64) / wall_secs;
    println!(
        "  {label:<32} (N={total_creates}): {:>9.1} creates/s | p50={:>7.2} us | p95={:>7.2} us | p99={:>7.2} us | mean={:>7.2} us | dups={duplicates} losses={losses} | dist={delta_counts:?}",
        creates_per_s,
        stats.p50 / 1_000.0,
        stats.p95 / 1_000.0,
        stats.p99 / 1_000.0,
        stats.mean / 1_000.0,
    );
}

fn bench_edge_rvrp_sync_on_cluster(
    cluster: &BenchIngestCluster,
    label: &str,
    phase_base: u64,
    clients: usize,
    warmup: usize,
    total_creates: usize,
) {
    assert_eq!(total_creates % clients, 0);
    assert_eq!(warmup % clients, 0);

    let prev_counts = cluster.committed_counts();
    let prev_total: usize = prev_counts.iter().sum();

    let rpc_addr = cluster.rpc_addr().expect("RVRP listener enabled");
    let raw_key = Arc::new(cluster.raw_key.clone());
    let warmup_per_client = warmup / clients;
    let creates_per_client = total_creates / clients;
    let start_barrier = Arc::new(Barrier::new(clients + 1));

    let mut handles = Vec::with_capacity(clients);
    for cid in 0..clients {
        let key_c = Arc::clone(&raw_key);
        let barrier_c = Arc::clone(&start_barrier);
        handles.push(thread::spawn(move || {
            let mut conn = SyncClientConn::connect(rpc_addr, ClientConnectConfig::default())
                .expect("connect SyncClientConn");
            let opts =
                CallOptions::with_auth(key_c.as_str()).with_deadline(Duration::from_secs(10));
            let mut req = CreateSandboxRequest {
                request_id: [0u8; 16],
                spec_digest: [0u8; 32],
                image_digest: [0u8; 32],
                tier: RpcJobTier::OnDemand,
                preemption: RpcPreemptionOutcome::Move,
                wait_ready: false,
                cpu_millis: 1000,
                memory_mib: 256,
                name: String::new(),
            };
            let mut req_buf = Vec::with_capacity(128);

            let mut warmup_ids = Vec::with_capacity(warmup_per_client);
            for i in 0..warmup_per_client {
                req.request_id = make_request_id_bytes(phase_base, cid as u64, i as u64);
                req_buf.clear();
                req.encode_into(&mut req_buf);
                let raw = conn
                    .call_unary_slice(METHOD_CREATE_SANDBOX, &req_buf, &opts)
                    .expect("RVRP sync warmup create");
                let resp = CreateSandboxResponse::decode(raw).expect("decode warmup resp");
                assert!(!resp.deduplicated, "unexpected warmup dedup");
                warmup_ids.push(JobId::new(resp.job_shard, resp.job_seq));
            }

            barrier_c.wait();

            let mut lats = Vec::with_capacity(creates_per_client);
            let mut timed_ids = Vec::with_capacity(creates_per_client);
            for i in 0..creates_per_client {
                req.request_id = make_request_id_bytes(phase_base + 1, cid as u64, i as u64);
                let t0 = Instant::now();
                req_buf.clear();
                req.encode_into(&mut req_buf);
                let raw = conn
                    .call_unary_slice(METHOD_CREATE_SANDBOX, &req_buf, &opts)
                    .expect("RVRP sync timed create");
                let resp = CreateSandboxResponse::decode(raw).expect("decode timed resp");
                let ns = t0.elapsed().as_nanos() as u64;
                assert!(!resp.deduplicated, "unexpected timed dedup");
                let jid = JobId::new(resp.job_shard, resp.job_seq);
                black_box(jid);
                lats.push(ns);
                timed_ids.push(jid);
            }

            drop(conn);
            (warmup_ids, timed_ids, lats)
        }));
    }

    start_barrier.wait();
    let wall_start = Instant::now();

    let mut all_lats = Vec::with_capacity(total_creates);
    let mut seen_ids = HashSet::with_capacity(warmup + total_creates);
    let mut total_returned = 0usize;
    for h in handles {
        let (w_ids, t_ids, lats) = h.join().expect("join RVRP sync comparator thread");
        total_returned += w_ids.len() + t_ids.len();
        for id in w_ids {
            seen_ids.insert(id);
        }
        for id in t_ids {
            seen_ids.insert(id);
        }
        all_lats.extend_from_slice(&lats);
    }
    let wall_secs = wall_start.elapsed().as_secs_f64();

    let post_counts = cluster.committed_counts();
    let post_total: usize = post_counts.iter().sum();
    let delta_counts: Vec<usize> = post_counts
        .iter()
        .zip(prev_counts.iter())
        .map(|(&a, &b)| a - b)
        .collect();
    let expected = warmup + total_creates;
    let duplicates = total_returned.saturating_sub(seen_ids.len());
    let losses = expected.saturating_sub(post_total.saturating_sub(prev_total));
    assert_eq!(duplicates, 0, "RVRP sync duplicates: {duplicates}");
    assert_eq!(losses, 0, "RVRP sync losses: {losses}");
    assert_eq!(post_total - prev_total, expected);

    let stats = summarize_ns(&mut all_lats);
    let creates_per_s = (total_creates as f64) / wall_secs;
    println!(
        "  {label:<32} (N={total_creates}): {:>9.1} creates/s | p50={:>7.2} us | p95={:>7.2} us | p99={:>7.2} us | mean={:>7.2} us | dups={duplicates} losses={losses} | dist={delta_counts:?}",
        creates_per_s,
        stats.p50 / 1_000.0,
        stats.p95 / 1_000.0,
        stats.p99 / 1_000.0,
        stats.mean / 1_000.0,
    );
}

fn run_arm5_http_vs_rvrp() {
    println!(
        "\n[5] Same-Run HTTP/1.1 Keep-Alive JSON vs RVRP Binary Edge (same live ApiServer + 4-shard MultiShardBackend + TenantRegistry, bw=0us, N={EDGE_CMP_CREATES}, warmup={EDGE_CMP_WARMUP})"
    );

    // c=1 group on one live ApiServer (exact same server/auth/rate-limiter/shards).
    let cluster_c1 = BenchIngestCluster::start_with_rpc("edge-cmp-c1", 4, Duration::ZERO);
    bench_edge_http_on_cluster(
        &cluster_c1,
        "HTTP/1.1 JSON  c=1 (1 conn)",
        10,
        1,
        EDGE_CMP_WARMUP,
        EDGE_CMP_CREATES,
    );
    bench_edge_rvrp_sync_on_cluster(
        &cluster_c1,
        "RVRP sync      c=1 (1 conn)",
        12,
        1,
        EDGE_CMP_WARMUP,
        EDGE_CMP_CREATES,
    );
    bench_edge_rvrp_on_cluster(
        &cluster_c1,
        "RVRP mux       c=1 (1 conn)",
        14,
        1,
        false,
        EDGE_CMP_WARMUP,
        EDGE_CMP_CREATES,
    );
    drop(cluster_c1);

    // c=8 group on one live ApiServer (HTTP 8 conns, RVRP sync 8 conns, RVRP mux 8 conns, RVRP 1 mux conn).
    let cluster_c8 = BenchIngestCluster::start_with_rpc("edge-cmp-c8", 4, Duration::ZERO);
    bench_edge_http_on_cluster(
        &cluster_c8,
        "HTTP/1.1 JSON  c=8 (8 conns)",
        20,
        8,
        EDGE_CMP_WARMUP,
        EDGE_CMP_CREATES,
    );
    bench_edge_rvrp_sync_on_cluster(
        &cluster_c8,
        "RVRP sync      c=8 (8 conns)",
        22,
        8,
        EDGE_CMP_WARMUP,
        EDGE_CMP_CREATES,
    );
    bench_edge_rvrp_on_cluster(
        &cluster_c8,
        "RVRP mux       c=8 (8 conns)",
        24,
        8,
        false,
        EDGE_CMP_WARMUP,
        EDGE_CMP_CREATES,
    );
    bench_edge_rvrp_on_cluster(
        &cluster_c8,
        "RVRP mux       c=8 (1 mux conn)",
        26,
        8,
        true,
        EDGE_CMP_WARMUP,
        EDGE_CMP_CREATES,
    );
    drop(cluster_c8);
}

/// Arm 6: one create per fresh TCP connection, so accept-to-serve latency is on the path
/// (SDK calls and the e2e create bench open a connection per request).
fn run_arm6_fresh_connection() {
    const WARMUP: usize = 200;
    const CREATES: usize = 2_000;
    println!("\n## Arm 6: fresh TCP connection per create (1 shard, c=1)");
    let cluster = BenchIngestCluster::start("fresh-conn", 1, Duration::from_micros(100));
    let addr = cluster.addr();
    let mut req_hex = String::with_capacity(32);
    let mut body = String::with_capacity(128);
    let mut latencies_ns = Vec::with_capacity(CREATES);
    for i in 0..WARMUP + CREATES {
        format_request_id_hex(6, 0, i as u64, &mut req_hex);
        body.clear();
        let _ = write!(
            &mut body,
            r#"{{"request_id":"{req_hex}","tier":"on-demand","memory_mib":256}}"#
        );
        let t0 = Instant::now();
        let mut client = KeepAliveHttpClient::connect(addr);
        let (status, resp_body) = client.post_json("/v1/sandboxes", &cluster.bearer_header, &body);
        let elapsed_ns = t0.elapsed().as_nanos() as u64;
        assert_eq!(
            status, 201,
            "fresh-connection create failed ({status}): {resp_body}"
        );
        drop(client);
        if i >= WARMUP {
            latencies_ns.push(elapsed_ns);
        }
    }
    let lat = summarize_ns(&mut latencies_ns);
    println!(
        "fresh-conn c=1 n={CREATES}: p50 {:.1} us, p95 {:.1} us, p99 {:.1} us, mean {:.1} us",
        lat.p50 / 1e3,
        lat.p95 / 1e3,
        lat.p99 / 1e3,
        lat.mean / 1e3
    );
    assert_eq!(
        cluster.committed_counts().iter().sum::<usize>(),
        WARMUP + CREATES
    );
}

/// Arm 7: what composing and writing the spec adds to a create. One server with a
/// `LocalDirStore` spec store, keep-alive c=1, the three forms interleaved: `spec_digest`,
/// inline creates that each write a new spec blob, inline creates that rewrite the same one.
fn run_arm7_inline_spec() {
    const WARMUP: usize = 200;
    const CREATES: usize = 2_000;
    println!("\n## Arm 7: inline image/argv/env/tty vs spec_digest (1 shard, c=1, keep-alive)");
    let temp_dir = TempDirGuard::new("inline-spec");
    let store = Arc::new(LocalDirStore::open(temp_dir.path().join("blobs")).expect("blob dir"));
    let (image, _) = store.put_data(b"bench image").expect("put image");
    let specs = SpecStore::new(store)
        .with_image_alias("bench", image)
        .expect("alias");
    let cluster = BenchIngestCluster::start_inner(
        temp_dir,
        1,
        Duration::from_micros(100),
        false,
        Some(specs),
    );
    let mut client = KeepAliveHttpClient::connect(cluster.addr());
    let digest = "ab".repeat(32);
    let labels = ["spec_digest", "inline, new spec", "inline, same spec"];
    let mut latencies_ns: [Vec<u64>; 3] = std::array::from_fn(|_| Vec::with_capacity(CREATES));
    let mut req_hex = String::with_capacity(32);
    let mut body = String::with_capacity(256);
    for i in 0..WARMUP + CREATES {
        for (form, lats) in latencies_ns.iter_mut().enumerate() {
            format_request_id_hex(70 + form as u64, 0, i as u64, &mut req_hex);
            body.clear();
            let _ = match form {
                0 => write!(
                    &mut body,
                    r#"{{"request_id":"{req_hex}","spec_digest":"{digest}","memory_mib":256}}"#
                ),
                1 => write!(
                    &mut body,
                    r#"{{"request_id":"{req_hex}","image":"bench","argv":["/bin/sh","-c","echo {i}"],"env":{{"TERM":"xterm"}},"memory_mib":256}}"#
                ),
                _ => write!(
                    &mut body,
                    r#"{{"request_id":"{req_hex}","image":"bench","argv":["/bin/sh","-c","echo"],"env":{{"TERM":"xterm"}},"memory_mib":256}}"#
                ),
            };
            let t0 = Instant::now();
            let (status, resp_body) =
                client.post_json("/v1/sandboxes", &cluster.bearer_header, &body);
            let elapsed_ns = t0.elapsed().as_nanos() as u64;
            assert_eq!(
                status, 201,
                "{} create failed ({status}): {resp_body}",
                labels[form]
            );
            if i >= WARMUP {
                lats.push(elapsed_ns);
            }
        }
    }
    for (label, lats) in labels.iter().zip(&mut latencies_ns) {
        let lat = summarize_ns(lats);
        println!(
            "{label:<18} n={CREATES}: p50 {:.1} us, p95 {:.1} us, p99 {:.1} us, mean {:.1} us",
            lat.p50 / 1e3,
            lat.p95 / 1e3,
            lat.p99 / 1e3,
            lat.mean / 1e3
        );
    }
    assert_eq!(
        cluster.committed_counts().iter().sum::<usize>(),
        3 * (WARMUP + CREATES)
    );
}

fn main() {
    println!("=== rvisor-infra-api release performance benchmark ===");
    println!(
        "Topology: loopback TCP HTTP/1.1 keep-alive + RVRP binary ApiServer + remote LogServer shards (ephemeral 127.0.0.1:0)"
    );

    let only: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a.starts_with("arm"))
        .collect();
    let arms: [(&str, fn()); 7] = [
        ("arm1", run_arm1_ingest),
        ("arm2", run_arm2_ingress_directory),
        ("arm3", run_arm3_alias_directory),
        ("arm4", run_arm4_internal_signer),
        ("arm5", run_arm5_http_vs_rvrp),
        ("arm6", run_arm6_fresh_connection),
        ("arm7", run_arm7_inline_spec),
    ];
    for (name, run) in arms {
        if only.is_empty() || only.iter().any(|a| a == name) {
            run();
        }
    }
}
