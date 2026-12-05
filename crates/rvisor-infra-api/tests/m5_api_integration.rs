#![forbid(unsafe_code)]

//! Comprehensive M5 C2 + C8 integration tests for `rvisor-infra-api`:
//! - Multi-shard deterministic routing over 3 real `LogServer` shards:
//!   - Small tenant (`HomeShard`) pinned to exact home shard
//!   - Large tenant (`SplitAcrossShards`) spread across shards with 0 duplicates on retries
//!   - `CreateMode::Resume` pinned to `job_id.shard`
//!   - Cross-shard `GET /v1/sandboxes`, direct `GET /v1/sandboxes/<job_id>`, and
//!     `POST /v1/sandboxes/<job_id>/terminate` carrying each shard's exact `LeaderTerm`
//! - Tenancy, salted API keys, cross-tenant isolation, token-bucket `429` + `Retry-After`,
//!   per-tier (`on-demand` vs `spot`) concurrent-job & memory quotas, idempotent retries
//!   never double-charged, and automatic quota release on shard log exit
//! - Tenant alias directory (`PUT/GET/DELETE /v1/aliases/{alias}`) with strict isolation
//! - Shared-address ingress name & certificate directory (Issue #105): platform wildcard
//!   vs `api.*`/`console.*` rejection, fail-closed custom domain ownership verification &
//!   revocation with monotonic `directory_version`, ACME HTTP-01 lookup, `ReplicaPool`
//!   targets, and private-key redaction in JSON & `Debug`
//! - Read-only `/v1/frontend/*` JSON display surface (Issue #98): always JSON, rejects
//!   `POST`/`PUT`/`DELETE` with `405 Method Not Allowed`
//! - Standalone CLI `--shard <id>=<host:port>` multi-shard startup

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, BalancingPolicy, CertificateMaterial, DirectoryError,
    ExposureMode, IngressDirectory, IngressRemoteSigner, IngressSignError, IngressSignRateLimit,
    IngressSignRequest, IngressSignScheme, IngressTarget, IngressWakeupError, IngressWakeupHandler,
    IngressWakeupRequest, IngressWakeupResult, MAX_WAKEUP_TIMEOUT_MS, MultiShardConfig,
    PrivateKeyBytes, ReplicaAddress, ReplicaEndpoint, ReplicaState, ShardEndpoint, TenantQuotaMode,
    TenantRecord, TenantRegistry, TierQuota, build_tls13_server_cert_verify_payload, home_shard,
    route_create,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{LogServer, ReadyReport, ShardLog, SharedShardLog};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason, ExitRecord,
    FrameHeader, HashAlgorithm, HostArch, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier,
    LeaderTerm, LeaseTerm, PlacementEpoch, PlacementRecord, PreemptionOutcome, RECORD_VERSION,
    TerminateRequest, TerminateResponse, TerminateStatus, WorkerMessage,
};

fn temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("{prefix}-"))
        .tempdir()
        .expect("create temp dir")
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-infra-api");
        Self(Some(child))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_for_addr_file(path: &Path, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(content) = fs::read_to_string(path)
            && let Ok(addr) = content.trim().parse::<SocketAddr>()
        {
            return addr;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("addr file {} was not written in time", path.display());
}

struct RawHttpResp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl RawHttpResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn http_send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) -> RawHttpResp {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
    for &(k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    stream.write_all(req.as_bytes()).expect("write request");

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    let n = reader
        .read_line(&mut status_line)
        .expect("read status line");
    assert!(n > 0, "unexpected EOF reading status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("invalid status line: {status_line:?}"));

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        let hn = reader.read_line(&mut line).expect("read header line");
        assert!(hn > 0, "unexpected EOF in headers");
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        let (k, v) = trimmed.split_once(':').expect("header colon");
        if k.eq_ignore_ascii_case("content-length") {
            content_length = v.trim().parse::<usize>().expect("parse Content-Length");
        }
        headers.push((k.trim().to_owned(), v.trim().to_owned()));
    }

    let body_bytes = if method == "HEAD" {
        let mut buf = Vec::new();
        reader
            .read_to_end(&mut buf)
            .expect("read HEAD response body");
        buf
    } else {
        let mut buf = vec![0u8; content_length];
        reader.read_exact(&mut buf).expect("read response body");
        buf
    };
    let body = String::from_utf8(body_bytes).expect("utf-8 body");
    RawHttpResp {
        status,
        headers,
        body,
    }
}

/// Extract a JSON string value for `"key":"value"` from compact serialized JSON.
fn extract_json_str(body: &str, key: &str) -> Option<String> {
    let pat = format!(r#""{key}":""#);
    let start = body.find(&pat)? + pat.len();
    let rest = &body[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

/// Extract a JSON unsigned integer value for `"key":123` from compact serialized JSON.
fn extract_json_u64(body: &str, key: &str) -> Option<u64> {
    let pat = format!(r#""{key}":"#);
    let start = body.find(&pat)? + pat.len();
    let rest = &body[start..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u64>().ok()
}

fn req_id_hex(seed: u8, tag: u8) -> (String, [u8; 16]) {
    let mut bytes = [0u8; 16];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = seed
            .wrapping_mul(31)
            .wrapping_add(tag)
            .wrapping_add(i as u8);
    }
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    (hex, bytes)
}

fn parse_job_id_str(s: &str) -> JobId {
    s.parse::<JobId>().expect("job id text")
}

fn derive_idem_request_id(tenant_id: u64, route_tag: &str, key: &str) -> [u8; 16] {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"rvisor.idempotency-key.v1\0");
    ctx.update(&tenant_id.to_le_bytes());
    ctx.update(route_tag.as_bytes());
    ctx.update(b"\0");
    ctx.update(key.as_bytes());
    let digest = ctx.finish();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest.as_ref()[..16]);
    out
}

struct MockWorker {
    addr: SocketAddr,
    received: Arc<Mutex<Vec<TerminateRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockWorker {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock worker");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let received = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let recv_c = Arc::clone(&received);
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
                        if stream.read_exact(&mut hdr_buf).is_err() {
                            continue;
                        }
                        let Ok(hdr) = FrameHeader::decode(&hdr_buf) else {
                            continue;
                        };
                        let mut full =
                            Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
                        full.extend_from_slice(&hdr_buf);
                        let mut payload = vec![0u8; hdr.payload_len as usize];
                        if stream.read_exact(&mut payload).is_err() {
                            continue;
                        }
                        full.extend_from_slice(&payload);
                        let Ok((_, msg)) = WorkerMessage::decode_frame(&full) else {
                            continue;
                        };
                        if let WorkerMessage::TerminateRequest(req) = msg {
                            recv_c.lock().unwrap().push(req);
                            let reply = WorkerMessage::TerminateResponse(TerminateResponse {
                                job_id: req.job_id,
                                status: TerminateStatus::Delivered,
                            });
                            let wire = reply.encode_frame(hdr.correlation_id).unwrap();
                            let _ = stream.write_all(&wire);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            received,
            stop,
            handle: Some(handle),
        }
    }

    fn take_received(&self) -> Vec<TerminateRequest> {
        std::mem::take(&mut *self.received.lock().unwrap())
    }
}

impl Drop for MockWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn start_three_shards(
    worker_addr: Option<SocketAddr>,
) -> (Vec<SharedShardLog>, Vec<LogServer>, MultiShardConfig) {
    let terms = [LeaderTerm(10), LeaderTerm(20), LeaderTerm(30)];
    let mut logs = Vec::new();
    let mut servers = Vec::new();
    let mut endpoints = Vec::new();

    for (idx, term) in terms.into_iter().enumerate() {
        let shard_id = idx as u16;
        let shared = SharedShardLog::new(ShardLog::in_memory(shard_id, term));
        if let Some(w_addr) = worker_addr {
            shared.register_worker(WorkerSummary {
                worker_id: 77,
                identity: "worker-77".into(),
                listen_addr: w_addr.to_string(),
                tunnel_addr: String::new(),
                arch: HostArch::X86_64,
                lease_term: LeaseTerm(5),
                total_cpu_millis: 16_000,
                free_cpu_millis: 14_000,
                total_memory_mib: 32_768,
                free_memory_mib: 28_672,
                reclaimable: false,
                draining: false,
                active_jobs: 0,
            });
        }
        let srv = LogServer::bind("127.0.0.1:0", shared.clone()).expect("bind shard server");
        endpoints.push(ShardEndpoint::single(shard_id, srv.local_addr()));
        logs.push(shared);
        servers.push(srv);
    }

    let cfg = MultiShardConfig::new(endpoints).with_batch_window(Duration::from_micros(200));
    (logs, servers, cfg)
}

#[test]
fn multi_shard_routing_home_shard_split_idempotent_retry_resume_and_cross_shard_ops() {
    let worker = MockWorker::start();
    let (logs, _servers, ms_cfg) = start_three_shards(Some(worker.addr));

    let tenants = TenantRegistry::new();
    let mut small = TenantRecord::new(101, "small-co", TenantQuotaMode::HomeShard);
    small.on_demand = TierQuota::unlimited();
    small.spot = TierQuota::unlimited();
    tenants.create_tenant(small).unwrap();
    let small_key = tenants.issue_api_key(101, "small").unwrap().plaintext_key;

    let mut large = TenantRecord::new(202, "large-co", TenantQuotaMode::SplitAcrossShards);
    large.on_demand = TierQuota::unlimited();
    large.spot = TierQuota::unlimited();
    tenants.create_tenant(large).unwrap();
    let large_key = tenants.issue_api_key(202, "large").unwrap().plaintext_key;

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::MultiShard(ms_cfg),
        )
        .with_api_key(Some("admin-root".into()))
        .with_tenants(tenants),
    )
    .expect("start multi-shard api");
    let addr = api.local_addr();

    let small_auth = format!("Bearer {small_key}");
    let large_auth = format!("Bearer {large_key}");
    let admin_auth = "Bearer admin-root";

    // 1. Small tenant (HomeShard): all 12 distinct creates MUST land on exact home_shard(101, 3).
    let expected_home = home_shard(101, 3);
    for i in 1..=12u8 {
        let (hex, _) = req_id_hex(i, 1);
        let resp = http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &small_auth),
                ("Content-Type", "application/json"),
                ("Idempotency-Key", &hex),
            ],
            "{}",
        );
        assert_eq!(resp.status, 201, "small create {i} failed: {}", resp.body);
        let jid = parse_job_id_str(&extract_json_str(&resp.body, "job_id").unwrap());
        assert_eq!(
            jid.shard, expected_home,
            "small tenant create {i} landed on wrong shard"
        );
    }
    for (sid, log) in logs.iter().enumerate() {
        let count_101 = log
            .list_jobs()
            .into_iter()
            .filter(|j| j.tenant_id == 101)
            .count();
        if sid as u16 == expected_home {
            assert_eq!(count_101, 12);
        } else {
            assert_eq!(
                count_101, 0,
                "non-home shard {sid} received small tenant job"
            );
        }
    }

    // 2. Large tenant (SplitAcrossShards): spread across all 3 shards AND idempotent retries hit
    //    exact same shard with zero cross-shard duplicates!
    let mut large_jobs: Vec<(String, JobId)> = Vec::new();
    let mut shards_hit = HashSet::new();
    for i in 1..=24u8 {
        let (hex, _) = req_id_hex(i, 99);
        let derived = derive_idem_request_id(202, "/v1/sandboxes", &hex);
        let expected_shard = route_create(202, &derived, 3, TenantQuotaMode::SplitAcrossShards);
        let resp = http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &large_auth),
                ("Content-Type", "application/json"),
                ("Idempotency-Key", &hex),
            ],
            "{}",
        );
        assert_eq!(resp.status, 201, "large create {i} failed: {}", resp.body);
        let jid = parse_job_id_str(&extract_json_str(&resp.body, "job_id").unwrap());
        assert_eq!(jid.shard, expected_shard);
        shards_hit.insert(jid.shard);
        large_jobs.push((hex, jid));
    }
    assert_eq!(
        shards_hit.len(),
        3,
        "large tenant should spread across all 3 shards, hit {shards_hit:?}"
    );

    let total_before_retries: usize = logs.iter().map(|l| l.list_jobs().len()).sum();
    assert_eq!(total_before_retries, 12 + 24);

    // Retry every large-tenant create -> MUST hit the exact same shard and produce 0 duplicates!
    for (hex, original_id) in &large_jobs {
        let retry = http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &large_auth),
                ("Content-Type", "application/json"),
                ("Idempotency-Key", hex),
            ],
            "{}",
        );
        assert_eq!(retry.status, 200, "retry failed: {}", retry.body);
        let retry_id = parse_job_id_str(&extract_json_str(&retry.body, "job_id").unwrap());
        assert_eq!(retry_id, *original_id, "retry produced duplicate JobId");
    }
    let total_after_retries: usize = logs.iter().map(|l| l.list_jobs().len()).sum();
    assert_eq!(
        total_after_retries, total_before_retries,
        "duplicates must be zero after retries"
    );

    // 3. Resume ALWAYS routes to `job_id.shard` regardless of request_id hash!
    let mut one_per_shard: [Option<JobId>; 3] = [None, None, None];
    for &(_, jid) in &large_jobs {
        if one_per_shard[jid.shard as usize].is_none() {
            one_per_shard[jid.shard as usize] = Some(jid);
        }
    }
    let resume_target = one_per_shard[2].expect("job on shard 2");
    let shard2_term = LeaderTerm(30);
    logs[2]
        .append_placement(
            shard2_term,
            PlacementRecord::assigned(
                resume_target,
                77,
                Attempt(1),
                PlacementEpoch(1),
                0,
                0,
                1_000,
            ),
        )
        .unwrap();
    logs[2]
        .record_manifest_owner(resume_target, [0xA1; 32], 1)
        .unwrap();
    logs[2]
        .append_exit(
            shard2_term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: resume_target,
                reason: ExitReason::Moved,
                worker_id: 77,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1_700_000_000_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();

    // Pick an Idempotency-Key whose create-hash points to a DIFFERENT shard than shard 2.
    let mut resume_hex = String::new();
    for cand in 0..=255u8 {
        let (h, _) = req_id_hex(cand, 211);
        let derived = derive_idem_request_id(202, "/v1/sandboxes/resume", &h);
        if route_create(202, &derived, 3, TenantQuotaMode::SplitAcrossShards) != 2 {
            resume_hex = h;
            break;
        }
    }
    let resume_path = format!("/v1/sandboxes/{resume_target}/resume");
    let r1 = http_send(
        addr,
        "POST",
        &resume_path,
        &[
            ("Authorization", &large_auth),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", &resume_hex),
        ],
        "{}",
    );
    assert_eq!(r1.status, 201, "resume failed: {}", r1.body);
    assert_eq!(
        parse_job_id_str(&extract_json_str(&r1.body, "job_id").unwrap()),
        resume_target
    );
    let r2 = http_send(
        addr,
        "POST",
        &resume_path,
        &[
            ("Authorization", &large_auth),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", &resume_hex),
        ],
        "{}",
    );
    assert_eq!(r2.status, 200, "resume retry failed: {}", r2.body);

    // 4. Cross-shard GET /v1/sandboxes aggregation & direct GET/terminate per shard!
    let all_list = http_send(
        addr,
        "GET",
        "/v1/sandboxes",
        &[
            ("Authorization", admin_auth),
            ("Accept", "application/json"),
        ],
        "",
    );
    assert_eq!(all_list.status, 200);
    for item in &one_per_shard {
        let jid = item.unwrap();
        let needle = format!(r#""job_id":"{}""#, jid);
        assert!(
            all_list.body.contains(&needle),
            "aggregated list missing {needle}"
        );
    }

    // Unknown shard returns 404 cleanly.
    let unknown_shard = http_send(
        addr,
        "GET",
        "/v1/sandboxes/job-01hg000000000001",
        &[
            ("Authorization", admin_auth),
            ("Accept", "application/json"),
        ],
        "",
    );
    assert_eq!(unknown_shard.status, 404);

    // Place one live job on each of shard 0, 1, 2 and terminate each -> verify exact per-shard LeaderTerm!
    let expected_terms = [LeaderTerm(10), LeaderTerm(20), LeaderTerm(30)];
    for s in 0..3 {
        let jid = one_per_shard[s].unwrap();
        let epoch = if s == 2 {
            PlacementEpoch(2) // resumed once
        } else {
            PlacementEpoch(1)
        };
        logs[s]
            .append_placement(
                expected_terms[s],
                PlacementRecord::assigned(jid, 77, Attempt(1), epoch, 0, 0, 1_000),
            )
            .unwrap();
        logs[s].report_ready(ReadyReport {
            job_id: jid,
            attempt: Attempt(1),
            epoch,
            ready: true,
            control_endpoint: format!("unix:///run/{}-{}.sock", jid.shard, jid.sequence),
            error_code: 0,
            error_message: String::new(),
        });

        let term_path = format!("/v1/sandboxes/{}/terminate", jid);
        let term = http_send(
            addr,
            "POST",
            &term_path,
            &[
                ("Authorization", &large_auth),
                ("Content-Type", "application/json"),
            ],
            r#"{"grace_ms":1500}"#,
        );
        assert_eq!(
            term.status, 200,
            "terminate shard {s} failed: {}",
            term.body
        );
        assert!(term.body.contains(r#""status":"delivered""#));

        let reqs = worker.take_received();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].job_id, jid);
        assert_eq!(reqs[0].leader_term, expected_terms[s]);
        assert_eq!(reqs[0].epoch, epoch);
        assert_eq!(reqs[0].grace_ms, 1500);
    }
}

#[test]
fn tenancy_isolation_rate_limits_per_tier_quotas_idempotent_retry_and_exit_release() {
    let (logs, _servers, ms_cfg) = start_three_shards(None);

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::MultiShard(ms_cfg),
        )
        .with_api_key(Some("admin-master-key".into())),
    )
    .expect("start api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();
    let admin_hdr = "Bearer admin-master-key";

    // 1. Create Tenant A via POST /internal/v1/tenants with tight per-tier quotas (on-demand vs spot).
    let create_ta = http_send(
        int_addr,
        "POST",
        "/internal/v1/tenants",
        &[
            ("Authorization", admin_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{
            "tenant_id": 10,
            "name": "tenant-alpha",
            "quota_mode": "home_shard",
            "on_demand": {"max_concurrent_jobs": 2, "max_create_rate_per_sec": 50, "max_memory_mib": 1024},
            "spot": {"max_concurrent_jobs": 1, "max_create_rate_per_sec": 50, "max_memory_mib": 512}
        }"#,
    );
    assert_eq!(create_ta.status, 201, "body={}", create_ta.body);

    let key_a_resp = http_send(
        int_addr,
        "POST",
        "/internal/v1/tenants/10/keys",
        &[
            ("Authorization", admin_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"label":"alpha-primary"}"#,
    );
    assert_eq!(key_a_resp.status, 201, "body={}", key_a_resp.body);
    let key_a = extract_json_str(&key_a_resp.body, "api_key").expect("issued api_key for A");
    assert!(key_a.starts_with("rvk_"));

    // GET /internal/v1/tenants/10 returns key metadata and NEVER exposes plaintext key or hash.
    let get_ta = http_send(
        int_addr,
        "GET",
        "/internal/v1/tenants/10",
        &[("Authorization", admin_hdr), ("Accept", "application/json")],
        "",
    );
    assert_eq!(get_ta.status, 200);
    assert!(get_ta.body.contains(r#""label":"alpha-primary""#));
    assert!(!get_ta.body.contains(&key_a));

    // 2. Create Tenant B with tight token-bucket rate limit (rate=2/s, burst=2).
    let create_tb = http_send(
        int_addr,
        "POST",
        "/internal/v1/tenants",
        &[
            ("Authorization", admin_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{
            "tenant_id": 20,
            "name": "tenant-beta",
            "quota_mode": "home_shard",
            "on_demand": {"max_concurrent_jobs": 10, "max_create_rate_per_sec": 2, "burst": 2, "max_memory_mib": 8192},
            "spot": {"max_concurrent_jobs": 10, "max_create_rate_per_sec": 10, "max_memory_mib": 8192},
            "issue_key": true
        }"#,
    );
    assert_eq!(create_tb.status, 201, "body={}", create_tb.body);
    let key_b = extract_json_str(&create_tb.body, "api_key").expect("issued api_key for B");

    let auth_a = format!("Bearer {key_a}");
    let auth_b = format!("Bearer {key_b}");

    // 3. Tenant A creates on-demand sandbox #1 (512 MiB) & binds alias "web".
    let (req_a1_hex, _) = req_id_hex(1, 10);
    let a1 = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", &req_a1_hex),
        ],
        r#"{"tier":"on-demand","ram_mib":512}"#,
    );
    assert_eq!(a1.status, 201, "body={}", a1.body);
    let a1_id_str = extract_json_str(&a1.body, "job_id").unwrap();
    let a1_id = parse_job_id_str(&a1_id_str);

    let put_alias_a = http_send(
        addr,
        "PUT",
        "/v1/aliases/web",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        &format!(r#"{{"job_id":"{a1_id_str}"}}"#),
    );
    assert_eq!(put_alias_a.status, 200, "body={}", put_alias_a.body);

    // 4. Cross-tenant isolation: Tenant B CANNOT view/terminate Tenant A's sandbox, read its alias,
    //    spoof tenant_id, or view Tenant A's tenant/quota records!
    let b_view_a = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{a1_id_str}"),
        &[("Authorization", &auth_b), ("Accept", "application/json")],
        "",
    );
    assert_eq!(b_view_a.status, 404, "Tenant B must not view Tenant A job");

    let b_term_a = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{a1_id_str}/terminate"),
        &[
            ("Authorization", &auth_b),
            ("Content-Type", "application/json"),
        ],
        "{}",
    );
    assert_eq!(
        b_term_a.status, 404,
        "Tenant B must not terminate Tenant A job"
    );

    let b_list = http_send(
        addr,
        "GET",
        "/v1/sandboxes",
        &[("Authorization", &auth_b), ("Accept", "application/json")],
        "",
    );
    assert_eq!(b_list.status, 200);
    assert!(
        !b_list.body.contains(&a1_id_str),
        "Tenant B list must not include Tenant A sandbox: {}",
        b_list.body
    );

    let b_alias = http_send(
        addr,
        "GET",
        "/v1/aliases/web",
        &[("Authorization", &auth_b), ("Accept", "application/json")],
        "",
    );
    assert_eq!(b_alias.status, 404, "Tenant B must not read Tenant A alias");

    let b_spoof = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_b),
            ("Content-Type", "application/json"),
        ],
        r#"{"tenant_id":10}"#,
    );
    assert_eq!(b_spoof.status, 403, "Tenant B must not spoof tenant_id=10");

    let b_inspect_a = http_send(
        int_addr,
        "GET",
        "/internal/v1/tenants/10/quotas",
        &[("Authorization", &auth_b), ("Accept", "application/json")],
        "",
    );
    assert_eq!(b_inspect_a.status, 403);
    assert_eq!(
        http_send(
            addr,
            "GET",
            "/v1/tenants/10/quotas",
            &[("Authorization", &auth_b)],
            "",
        )
        .status,
        404
    );

    // 5. Token-bucket rate limiter for Tenant B (burst=2, rate=2/s): 3rd immediate create -> 429 + Retry-After!
    let b1 = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_b),
            ("Content-Type", "application/json"),
        ],
        r#"{"tier":"on-demand","ram_mib":256}"#,
    );
    assert_eq!(b1.status, 201, "b1 failed: {}", b1.body);
    let b1_id_str = extract_json_str(&b1.body, "job_id").unwrap();

    let b2 = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_b),
            ("Content-Type", "application/json"),
        ],
        r#"{"tier":"on-demand","ram_mib":256}"#,
    );
    assert_eq!(b2.status, 201, "b2 failed: {}", b2.body);

    let b3_throttled = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_b),
            ("Content-Type", "application/json"),
        ],
        r#"{"tier":"on-demand","ram_mib":256}"#,
    );
    assert_eq!(
        b3_throttled.status, 429,
        "expected 429 Too Many Requests, got {}: {}",
        b3_throttled.status, b3_throttled.body
    );
    let retry_after = b3_throttled
        .header("retry-after")
        .expect("missing Retry-After header on 429");
    assert!(retry_after.parse::<u64>().unwrap() >= 1);
    assert!(
        b3_throttled
            .body
            .contains(r#""error":"rate_limit_exceeded""#)
    );

    // Tenant B can still bind its own alias "web" independently of Tenant A!
    let put_alias_b = http_send(
        addr,
        "PUT",
        "/v1/aliases/web",
        &[
            ("Authorization", &auth_b),
            ("Content-Type", "application/json"),
        ],
        &format!(r#"{{"job_id":"{b1_id_str}"}}"#),
    );
    assert_eq!(put_alias_b.status, 200);
    assert_eq!(
        extract_json_str(
            &http_send(
                addr,
                "GET",
                "/v1/aliases/web",
                &[("Authorization", &auth_a)],
                ""
            )
            .body,
            "job_id"
        ),
        Some(a1_id_str.clone())
    );
    assert_eq!(
        extract_json_str(
            &http_send(
                addr,
                "GET",
                "/v1/aliases/web",
                &[("Authorization", &auth_b)],
                ""
            )
            .body,
            "job_id"
        ),
        Some(b1_id_str.clone())
    );
    assert_eq!(
        http_send(
            addr,
            "DELETE",
            "/v1/aliases/web",
            &[("Authorization", &auth_b)],
            ""
        )
        .status,
        200
    );
    assert_eq!(
        http_send(
            addr,
            "GET",
            "/v1/aliases/web",
            &[("Authorization", &auth_b)],
            ""
        )
        .status,
        404
    );
    assert_eq!(
        http_send(
            addr,
            "GET",
            "/v1/aliases/web",
            &[("Authorization", &auth_a)],
            ""
        )
        .status,
        200
    );

    // 6. Per-tier quotas (on-demand vs spot), idempotent retry NOT double-charged, and exit release!
    let (req_a2_hex, _) = req_id_hex(2, 10);
    let a2_body = r#"{"tier":"on-demand","ram_mib":512}"#;
    let a2 = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", &req_a2_hex),
        ],
        a2_body,
    );
    assert_eq!(a2.status, 201, "a2 failed: {}", a2.body);
    let a2_id_str = extract_json_str(&a2.body, "job_id").unwrap();

    // Idempotent retry of a2 while at 2/2 jobs & 1024/1024 MiB MUST return 200 and NOT double-charge!
    let a2_retry = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", &req_a2_hex),
        ],
        a2_body,
    );
    assert_eq!(
        a2_retry.status, 200,
        "idempotent retry must not fail quota: {}",
        a2_retry.body
    );
    assert_eq!(extract_json_str(&a2_retry.body, "job_id"), Some(a2_id_str));

    // 3rd on-demand job exceeds max_concurrent_jobs=2 -> 403 quota_exceeded!
    let a3_denied = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"tier":"on-demand","ram_mib":256}"#,
    );
    assert_eq!(a3_denied.status, 403, "body={}", a3_denied.body);
    assert!(a3_denied.body.contains(r#""error":"quota_exceeded""#));
    assert!(a3_denied.body.contains(r#""quota":"concurrent_jobs""#));

    // Spot tier has its own independent quota (1 job, 512 MiB) -> 1st spot job succeeds!
    let a_spot1 = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"tier":"spot","ram_mib":512}"#,
    );
    assert_eq!(a_spot1.status, 201, "spot1 failed: {}", a_spot1.body);

    // 2nd spot job rejected by spot tier quota!
    let a_spot2 = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"tier":"spot","ram_mib":256}"#,
    );
    assert_eq!(a_spot2.status, 403, "body={}", a_spot2.body);
    assert!(a_spot2.body.contains(r#""tier":"spot""#));

    // Transition a1_id to Exited directly in its shard log -> quota automatically released!
    let a1_shard = a1_id.shard as usize;
    let shard_term = [LeaderTerm(10), LeaderTerm(20), LeaderTerm(30)][a1_shard];
    logs[a1_shard]
        .append_placement(
            shard_term,
            PlacementRecord::assigned(a1_id, 1, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
        )
        .unwrap();
    logs[a1_shard]
        .append_exit(
            shard_term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: a1_id,
                reason: ExitReason::Exited,
                worker_id: 1,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1_700_000_001_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();

    // Inspect quotas via public GET /v1/quotas and internal GET /internal/v1/tenants/10/quotas
    // -> both show reconciled usage (1 on-demand job, 512 MiB).
    let pub_q = http_send(
        addr,
        "GET",
        "/v1/quotas",
        &[("Authorization", &auth_a), ("Accept", "application/json")],
        "",
    );
    assert_eq!(pub_q.status, 200, "body={}", pub_q.body);
    assert!(
        extract_json_str(&pub_q.body, "workspace_id")
            .as_deref()
            .is_some_and(|w| w.starts_with("ws-")),
        "expected opaque ws-* workspace_id: {}",
        pub_q.body
    );
    assert!(pub_q.body.contains(r#""active_jobs":1"#));
    assert!(pub_q.body.contains(r#""active_memory_mib":512"#));
    assert!(!pub_q.body.contains("per_shard"));

    let q_resp = http_send(
        int_addr,
        "GET",
        "/internal/v1/tenants/10/quotas",
        &[("Authorization", &auth_a), ("Accept", "application/json")],
        "",
    );
    assert_eq!(q_resp.status, 200, "body={}", q_resp.body);
    assert!(q_resp.body.contains(r#""active_jobs":1"#));
    assert!(q_resp.body.contains(r#""active_memory_mib":512"#));

    // Memory quota enforcement: 512 active + 768 requested = 1280 > 1024 -> 403 memory_mib!
    let mem_denied = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"tier":"on-demand","ram_mib":768}"#,
    );
    assert_eq!(mem_denied.status, 403, "body={}", mem_denied.body);
    assert!(mem_denied.body.contains(r#""quota":"memory_mib""#));

    // 512 active + 512 requested = 1024 <= 1024 -> succeeds because a1_id exited!
    let a3_ok = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"tier":"on-demand","ram_mib":512}"#,
    );
    assert_eq!(
        a3_ok.status, 201,
        "quota should be freed after exit: {}",
        a3_ok.body
    );
}

#[test]
fn ingress_directory_domain_isolation_fail_closed_verification_and_cert_redaction() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(
            1,
            "tenant-one",
            TenantQuotaMode::HomeShard,
        ))
        .unwrap();
    tenants
        .create_tenant(TenantRecord::new(
            2,
            "tenant-two",
            TenantQuotaMode::HomeShard,
        ))
        .unwrap();
    let key1 = tenants.issue_api_key(1, "k1").unwrap().plaintext_key;
    let key2 = tenants.issue_api_key(2, "k2").unwrap().plaintext_key;

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log),
        )
        .with_api_key(Some("admin-secret".into()))
        .with_tenants(tenants)
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap()),
    )
    .expect("start api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();

    let auth1 = format!("Bearer {key1}");
    let auth2 = format!("Bearer {key2}");
    let auth_admin = "Bearer admin-secret";

    // Create two real sandboxes owned by Tenant 1 so fail-closed route ownership validation (B3) succeeds.
    let s1 = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        r#"{"ram_mib":256}"#,
    );
    assert_eq!(s1.status, 201, "body={}", s1.body);
    let s1_id = extract_json_str(&s1.body, "job_id").unwrap();
    let s2 = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        r#"{"ram_mib":256}"#,
    );
    assert_eq!(s2.status, 201, "body={}", s2.body);
    let s2_id = extract_json_str(&s2.body, "job_id").unwrap();

    // 1. Platform wildcard label accepted & normalized lowercase; lookup resolves immediately.
    let wild_route = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{
                "hostname": "Hello-World.Apps.Rvisor.Local",
                "exposure_mode": "shared_proxy",
                "target": {{"kind": "single_job", "job_id": "{s1_id}", "network_id": 1, "port": 8080, "tls_mode": "terminate"}}
            }}"#
        ),
    );
    assert_eq!(wild_route.status, 201, "body={}", wild_route.body);
    assert!(
        wild_route
            .body
            .contains(r#""hostname":"hello-world.apps.rvisor.local""#)
    );

    let wild_lookup = http_send(
        int_addr,
        "GET",
        "/internal/v1/ingress/lookup?host=HELLO-WORLD.APPS.RVISOR.LOCAL",
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(wild_lookup.status, 200, "body={}", wild_lookup.body);
    assert!(wild_lookup.body.contains(r#""routable":true"#));
    assert!(
        wild_lookup
            .body
            .contains(r#""domain_kind":"platform_wildcard""#)
    );
    assert!(
        wild_lookup
            .body
            .contains(r#""exposure_mode":"shared_proxy""#)
    );

    // Multi-label platform wildcard rejected.
    let nested_wild = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"a.b.apps.rvisor.local","job_id":"job-0000000000000001"}"#,
    );
    assert_eq!(nested_wild.status, 400, "body={}", nested_wild.body);

    // 2. api.* and console.* strictly rejected for tenant registration!
    for reserved in [
        "api.rvisor.dev",
        "console.rvisor.dev",
        "api.apps.rvisor.local",
        "console.apps.rvisor.local",
    ] {
        let dom_rej = http_send(
            addr,
            "POST",
            "/v1/ingress/domains",
            &[
                ("Authorization", &auth1),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"hostname":"{reserved}"}}"#),
        );
        assert_eq!(
            dom_rej.status, 403,
            "{reserved} should be 403: {}",
            dom_rej.body
        );
        assert!(dom_rej.body.contains(r#""error":"reserved_domain""#));

        let route_rej = http_send(
            addr,
            "POST",
            "/v1/ingress/routes",
            &[
                ("Authorization", &auth1),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"hostname":"{reserved}","job_id":"{s1_id}"}}"#),
        );
        assert_eq!(
            route_rej.status, 403,
            "{reserved} route should be 403: {}",
            route_rej.body
        );
    }

    // 3. Custom domain starts PendingOwnership -> lookup FAILS CLOSED!
    let reg_dom = http_send(
        addr,
        "POST",
        "/v1/ingress/domains",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"Shop.CustomDomain.Org"}"#,
    );
    assert_eq!(reg_dom.status, 201, "body={}", reg_dom.body);
    assert!(
        reg_dom
            .body
            .contains(r#""ownership_state":"pending_ownership""#)
    );
    let txt_token = extract_json_str(&reg_dom.body, "txt_token").expect("txt_token");
    assert!(
        !reg_dom.body.contains("directory_version"),
        "public domain register should strip directory_version: {}",
        reg_dom.body
    );
    let v_pending = api.ingress().directory_version();

    // Attach ReplicaPool route to the pending custom domain.
    let pool_route = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{
                "hostname": "shop.customdomain.org",
                "exposure_mode": "dedicated_url",
                "target": {{
                    "kind": "replica_pool",
                    "service_id": "svc-shop",
                    "network_id": 1,
                    "balancing_policy": {{"kind": "bounded_consistent_hash", "key": "client_ip", "load_bound": 125}},
                    "scale_from_zero": true,
                    "drain_timeout_ms": 12000,
                    "replicas": [
                        {{"job_id": "{s1_id}", "port": 8443, "state": "ready", "reported_load_score": 10}},
                        {{"job_id": "{s2_id}", "port": 8443, "state": "draining", "reported_load_score": 80}}
                    ]
                }}
            }}"#
        ),
    );
    assert_eq!(pool_route.status, 201, "body={}", pool_route.body);

    // Unverified custom domain MUST fail closed on lookup!
    let lookup_unverified = http_send(
        int_addr,
        "GET",
        "/internal/v1/ingress/lookup?host=shop.customdomain.org",
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(
        lookup_unverified.status, 403,
        "unverified domain must fail closed: {}",
        lookup_unverified.body
    );
    assert!(lookup_unverified.body.contains(r#""routable":false"#));
    assert!(
        lookup_unverified
            .body
            .contains(r#""error":"domain_not_verified""#)
    );

    // ACME HTTP-01 challenge works while PendingOwnership.
    let put_acme = http_send(
        addr,
        "PUT",
        "/v1/ingress/acme/shop.customdomain.org/challenge-xyz",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        r#"{"key_authorization":"challenge-xyz.jwk-thumbprint"}"#,
    );
    assert_eq!(put_acme.status, 200, "body={}", put_acme.body);
    let get_acme = http_send(
        int_addr,
        "GET",
        "/internal/v1/ingress/acme/SHOP.CUSTOMDOMAIN.ORG/challenge-xyz",
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(get_acme.status, 200);
    assert!(
        get_acme
            .body
            .contains(r#""key_authorization":"challenge-xyz.jwk-thumbprint""#)
    );
    assert!(
        get_acme.body.contains(r#""directory_epoch":""#),
        "the edge's ACME lookup carries the directory epoch: {}",
        get_acme.body
    );

    // Neither Tenant 2 nor Tenant 1 can self-verify custom domains (B7)!
    let wrong_tenant_verify = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/domains/shop.customdomain.org/verify",
        &[
            ("Authorization", &auth2),
            ("Content-Type", "application/json"),
        ],
        &format!(r#"{{"txt_token":"{txt_token}"}}"#),
    );
    assert_eq!(wrong_tenant_verify.status, 403);

    let self_verify = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/domains/shop.customdomain.org/verify",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        &format!(r#"{{"txt_token":"{txt_token}"}}"#),
    );
    assert_eq!(
        self_verify.status, 403,
        "tenant self-verification must be rejected (B7)"
    );

    // Admin attests out-of-band DNS TXT verification with correct TXT token -> directory_version bumps and lookup resolves!
    let verified = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/domains/shop.customdomain.org/verify",
        &[
            ("Authorization", auth_admin),
            ("Content-Type", "application/json"),
        ],
        &format!(r#"{{"txt_token":"{txt_token}"}}"#),
    );
    assert_eq!(verified.status, 200, "body={}", verified.body);
    assert!(verified.body.contains(r#""ownership_state":"verified""#));
    let v_verified = extract_json_u64(&verified.body, "directory_version").unwrap();
    assert!(v_verified > v_pending);

    let lookup_ok = http_send(
        int_addr,
        "GET",
        "/internal/v1/ingress/lookup?host=SHOP.CUSTOMDOMAIN.ORG",
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(lookup_ok.status, 200, "body={}", lookup_ok.body);
    assert!(lookup_ok.body.contains(r#""routable":true"#));
    assert!(
        lookup_ok
            .body
            .contains(r#""exposure_mode":"dedicated_url""#)
    );
    assert!(lookup_ok.body.contains(r#""kind":"replica_pool""#));
    assert!(lookup_ok.body.contains(r#""scale_from_zero":true"#));
    assert_eq!(
        extract_json_u64(&lookup_ok.body, "directory_version"),
        Some(v_verified)
    );

    // 4. Certificate key source: stores verified custom cert with server-assigned opaque cert-* ID,
    //    rejects caller-supplied cert_id, redacts private key in JSON & Debug!
    let secret_pem = "PRIVATE-KEY-BYTES-TOP-SECRET-987654321";
    let rejected_cert = http_send(
        addr,
        "POST",
        "/v1/ingress/certs",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{
                "cert_id": 500,
                "hostname": "shop.customdomain.org",
                "cert_chain_pem": "-----BEGIN CERTIFICATE-----\nLEAF\n-----END CERTIFICATE-----",
                "private_key": "{secret_pem}"
            }}"#
        ),
    );
    assert_eq!(
        rejected_cert.status, 400,
        "caller-supplied cert_id must be rejected: {}",
        rejected_cert.body
    );

    let store_cert = http_send(
        addr,
        "POST",
        "/v1/ingress/certs",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{
                "hostname": "shop.customdomain.org",
                "cert_chain_pem": "-----BEGIN CERTIFICATE-----\nLEAF\n-----END CERTIFICATE-----",
                "private_key": "{secret_pem}"
            }}"#
        ),
    );
    assert_eq!(store_cert.status, 201, "body={}", store_cert.body);
    assert!(!store_cert.body.contains(secret_pem));
    assert!(!store_cert.body.contains("private_key"));
    let cert_id_str = extract_json_str(&store_cert.body, "cert_id").expect("opaque cert_id");
    assert!(
        cert_id_str.starts_with("cert-"),
        "expected opaque cert-* ID, got {cert_id_str}"
    );
    let cert_id_u64 =
        rvisor_common::id::parse_opaque_id_u64(rvisor_common::id::ID_PREFIX_CERT, &cert_id_str)
            .expect("decode opaque cert_id");

    let get_cert = http_send(
        addr,
        "GET",
        &format!("/v1/ingress/certs/{cert_id_str}"),
        &[("Authorization", &auth1)],
        "",
    );
    assert_eq!(get_cert.status, 200);
    assert!(!get_cert.body.contains(secret_pem));
    assert!(!get_cert.body.contains("private_key"));

    // Direct Rust signer boundary check: unauthorized caller denied, authorized caller succeeds with Debug redaction.
    assert_eq!(
        api.certs().fetch_for_signer(false, 1, cert_id_u64),
        Err(DirectoryError::UnauthorizedSigner)
    );
    let mat = api.certs().fetch_for_signer(true, 1, cert_id_u64).unwrap();
    assert_eq!(mat.private_key.as_bytes(), secret_pem.as_bytes());
    let dbg_out = format!("{mat:?}");
    assert!(!dbg_out.contains(secret_pem));
    assert!(dbg_out.contains("<redacted-private-key>"));

    // 5. Revoking domain bumps directory_version and IMMEDIATELY fails closed on lookup + ACME + signer!
    let revoked = http_send(
        addr,
        "POST",
        "/v1/ingress/domains/shop.customdomain.org/revoke",
        &[("Authorization", &auth1)],
        "",
    );
    assert_eq!(revoked.status, 200, "body={}", revoked.body);
    assert!(revoked.body.contains(r#""ownership_state":"revoked""#));
    let v_revoked = api.ingress().directory_version();
    assert!(v_revoked > v_verified);

    let lookup_revoked = http_send(
        int_addr,
        "GET",
        "/internal/v1/ingress/lookup?host=shop.customdomain.org",
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(
        lookup_revoked.status, 403,
        "revoked domain must fail closed"
    );
    assert!(lookup_revoked.body.contains(r#""error":"domain_revoked""#));
    assert!(lookup_revoked.body.contains(r#""routable":false"#));
    assert_eq!(
        extract_json_u64(&lookup_revoked.body, "directory_version"),
        Some(v_revoked)
    );

    let acme_after_revoke = http_send(
        int_addr,
        "GET",
        "/internal/v1/ingress/acme/shop.customdomain.org/challenge-xyz",
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(acme_after_revoke.status, 404);
}

#[test]
fn frontend_readonly_json_surface_and_method_restrictions() {
    let worker = MockWorker::start();
    let (_logs, _servers, ms_cfg) = start_three_shards(Some(worker.addr));

    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(1, "fe-one", TenantQuotaMode::HomeShard))
        .unwrap();
    tenants
        .create_tenant(TenantRecord::new(2, "fe-two", TenantQuotaMode::HomeShard))
        .unwrap();
    let key1 = tenants.issue_api_key(1, "k1").unwrap().plaintext_key;
    let key2 = tenants.issue_api_key(2, "k2").unwrap().plaintext_key;

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::MultiShard(ms_cfg),
        )
        .with_api_key(Some("admin-fe".into()))
        .with_tenants(tenants),
    )
    .expect("start api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();

    let auth1 = format!("Bearer {key1}");
    let auth2 = format!("Bearer {key2}");
    let auth_admin = "Bearer admin-fe";

    let sb1 = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        r#"{"ram_mib":256}"#,
    );
    assert_eq!(sb1.status, 201);
    let sb1_id = extract_json_str(&sb1.body, "job_id").unwrap();

    let sb2 = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth2),
            ("Content-Type", "application/json"),
        ],
        r#"{"ram_mib":512}"#,
    );
    assert_eq!(sb2.status, 201);
    let sb2_id = extract_json_str(&sb2.body, "job_id").unwrap();

    // 0. Legacy /v1/frontend/* routes are removed (404 JSON on public listener).
    for legacy in [
        "/v1/frontend/sandboxes",
        &format!("/v1/frontend/sandboxes/{sb1_id}"),
        "/v1/frontend/workers",
        "/v1/frontend/quotas",
    ] {
        let resp = http_send(
            addr,
            "GET",
            legacy,
            &[("Authorization", auth_admin), ("Accept", "text/plain")],
            "",
        );
        assert_eq!(
            resp.status, 404,
            "legacy {legacy} must be 404: {}",
            resp.body
        );
        assert_eq!(resp.header("content-type"), Some("application/json"));
    }

    // 1. Public /v1/* and internal /internal/v1/workers ALWAYS return application/json even with Accept: text/plain!
    for (target_addr, path, auth) in [
        (addr, "/v1/sandboxes", auth_admin),
        (addr, &format!("/v1/sandboxes/{sb1_id}"), auth_admin),
        (addr, "/v1/quotas", auth1.as_str()),
        (int_addr, "/internal/v1/workers", auth_admin),
    ] {
        let resp = http_send(
            target_addr,
            "GET",
            path,
            &[("Authorization", auth), ("Accept", "text/plain")],
            "",
        );
        assert_eq!(resp.status, 200, "GET {path} failed: {}", resp.body);
        assert_eq!(
            resp.header("content-type"),
            Some("application/json"),
            "GET {path} must always return JSON"
        );
    }

    // Tenant 2's view is strictly scoped to Tenant 2 (cannot see Tenant 1's sandbox!).
    let t2_list = http_send(
        addr,
        "GET",
        "/v1/sandboxes",
        &[("Authorization", &auth2)],
        "",
    );
    assert_eq!(t2_list.status, 200);
    assert!(t2_list.body.contains(&sb2_id));
    assert!(!t2_list.body.contains(&sb1_id));

    let t2_get_t1 = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{sb1_id}"),
        &[("Authorization", &auth2)],
        "",
    );
    assert_eq!(t2_get_t1.status, 404);
    assert_eq!(t2_get_t1.header("content-type"), Some("application/json"));

    // 2. Read-only /v1/quotas and /internal/v1/workers reject mutating methods with 405 Method Not Allowed + JSON!
    for method in ["POST", "PUT", "PATCH", "DELETE"] {
        for (target_addr, path, auth) in [
            (addr, "/v1/quotas", auth1.as_str()),
            (int_addr, "/internal/v1/workers", auth_admin),
        ] {
            let resp = http_send(
                target_addr,
                method,
                path,
                &[("Authorization", auth), ("Accept", "text/plain")],
                "{}",
            );
            assert_eq!(
                resp.status, 405,
                "{method} {path} must be 405 Method Not Allowed, got {}: {}",
                resp.status, resp.body
            );
            assert_eq!(resp.header("content-type"), Some("application/json"));
            assert_eq!(resp.header("allow"), Some("GET, HEAD"));
            assert!(resp.body.contains(r#""error":"method_not_allowed""#));
        }
    }
}

fn extract_all_job_ids(body: &str) -> Vec<JobId> {
    let mut ids = Vec::new();
    let mut rest = body;
    let pat = r#""job_id":""#;
    while let Some(pos) = rest.find(pat) {
        rest = &rest[pos + pat.len()..];
        let end = rest.find('"').expect("closing quote for job_id");
        ids.push(parse_job_id_str(&rest[..end]));
        rest = &rest[end + 1..];
    }
    ids
}

#[test]
fn frontend_sandboxes_cursor_pagination_walk_forward_errors_tenancy_and_state_filter() {
    let worker = MockWorker::start();
    let (logs, _servers, ms_cfg) = start_three_shards(Some(worker.addr));
    let terms = [LeaderTerm(10), LeaderTerm(20), LeaderTerm(30)];

    let tenants = TenantRegistry::new();
    let mut t1 = TenantRecord::new(10, "fe-page-one", TenantQuotaMode::SplitAcrossShards);
    t1.on_demand = TierQuota::unlimited();
    t1.spot = TierQuota::unlimited();
    tenants.create_tenant(t1).unwrap();

    let mut t2 = TenantRecord::new(20, "fe-page-two", TenantQuotaMode::SplitAcrossShards);
    t2.on_demand = TierQuota::unlimited();
    t2.spot = TierQuota::unlimited();
    tenants.create_tenant(t2).unwrap();

    let key1 = tenants.issue_api_key(10, "k1").unwrap().plaintext_key;
    let key2 = tenants.issue_api_key(20, "k2").unwrap().plaintext_key;

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::MultiShard(ms_cfg),
        )
        .with_api_key(Some("admin-page".into()))
        .with_tenants(tenants),
    )
    .expect("start api");
    let addr = api.local_addr();

    let auth1 = format!("Bearer {key1}");
    let auth2 = format!("Bearer {key2}");
    let auth_admin = "Bearer admin-page";

    // 0. Empty list pagination: `next_cursor: null` and a `watermark` that `after=` accepts.
    let empty_p1 = http_send(
        addr,
        "GET",
        "/v1/sandboxes?limit=10",
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(empty_p1.status, 200, "empty p1={}", empty_p1.body);
    assert!(extract_all_job_ids(&empty_p1.body).is_empty());
    assert!(empty_p1.body.contains(r#""next_cursor":null"#));
    assert_eq!(extract_json_u64(&empty_p1.body, "limit"), Some(10));
    let empty_wm = extract_json_str(&empty_p1.body, "watermark").expect("empty watermark");

    let empty_after = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes?after={empty_wm}"),
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(empty_after.status, 200, "empty after={}", empty_after.body);
    assert!(extract_all_job_ids(&empty_after.body).is_empty());
    assert!(!empty_after.body.contains(r#""next_cursor""#));
    assert_eq!(
        extract_json_str(&empty_after.body, "watermark").as_deref(),
        Some(empty_wm.as_str())
    );

    // Create 8 jobs for tenant 10 and 4 jobs for tenant 20 across the 3 shards.
    let mut t1_initial = Vec::new();
    for i in 1..=8u8 {
        let (hex, _) = req_id_hex(i, 10);
        let r = http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &auth1),
                ("Content-Type", "application/json"),
                ("Idempotency-Key", &hex),
            ],
            r#"{"ram_mib":256}"#,
        );
        assert_eq!(r.status, 201, "create t1[{i}] failed: {}", r.body);
        t1_initial.push(parse_job_id_str(
            &extract_json_str(&r.body, "job_id").unwrap(),
        ));
    }

    let mut t2_initial = Vec::new();
    for i in 1..=4u8 {
        let (hex, _) = req_id_hex(i, 20);
        let r = http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &auth2),
                ("Content-Type", "application/json"),
                ("Idempotency-Key", &hex),
            ],
            r#"{"ram_mib":256}"#,
        );
        assert_eq!(r.status, 201, "create t2[{i}] failed: {}", r.body);
        t2_initial.push(parse_job_id_str(
            &extract_json_str(&r.body, "job_id").unwrap(),
        ));
    }

    // 1. Unpaginated response (no limit/cursor/after): includes summary, omits pagination keys.
    let unpag = http_send(
        addr,
        "GET",
        "/v1/sandboxes",
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(unpag.status, 200);
    assert!(unpag.body.contains(r#""summary":{"#));
    assert!(unpag.body.contains(r#""total":12"#));
    assert!(!unpag.body.contains(r#""next_cursor""#));
    assert!(!unpag.body.contains(r#""watermark""#));
    assert!(!unpag.body.contains(r#""limit""#));

    // 2. Multi-page backward walk as admin while creating new jobs between pages.
    let p1 = http_send(
        addr,
        "GET",
        "/v1/sandboxes?limit=3",
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(p1.status, 200, "p1={}", p1.body);
    assert_eq!(extract_json_u64(&p1.body, "limit"), Some(3));
    assert!(!p1.body.contains(r#""summary""#));
    let admin_wm = extract_json_str(&p1.body, "watermark").expect("watermark on p1");
    let admin_p1_cursor = extract_json_str(&p1.body, "next_cursor").expect("next_cursor on p1");

    // Create 2 new jobs mid-walk (must NOT appear in the backward walk, MUST appear in `after`).
    let mut created_mid_walk = Vec::new();
    for i in 101..=102u8 {
        let (hex, _) = req_id_hex(i, 99);
        let r = http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &auth1),
                ("Content-Type", "application/json"),
                ("Idempotency-Key", &hex),
            ],
            r#"{"ram_mib":256}"#,
        );
        assert_eq!(r.status, 201, "mid-walk create failed: {}", r.body);
        created_mid_walk.push(parse_job_id_str(
            &extract_json_str(&r.body, "job_id").unwrap(),
        ));
    }

    let mut walked = extract_all_job_ids(&p1.body);
    assert_eq!(walked.len(), 3);
    let mut next_cur = Some(admin_p1_cursor.clone());
    while let Some(tok) = next_cur {
        let resp = http_send(
            addr,
            "GET",
            &format!("/v1/sandboxes?limit=3&cursor={tok}"),
            &[("Authorization", auth_admin)],
            "",
        );
        assert_eq!(resp.status, 200, "walk page failed: {}", resp.body);
        assert!(!resp.body.contains(r#""summary""#));
        assert_eq!(extract_json_u64(&resp.body, "limit"), Some(3));
        assert_eq!(
            extract_json_str(&resp.body, "watermark").as_deref(),
            Some(admin_wm.as_str())
        );
        let ids = extract_all_job_ids(&resp.body);
        assert!(ids.len() <= 3);
        walked.extend(ids);
        if resp.body.contains(r#""next_cursor":null"#) {
            next_cur = None;
        } else {
            next_cur = Some(extract_json_str(&resp.body, "next_cursor").expect("next_cursor"));
        }
    }

    // Walk order must be strictly descending by (sequence, shard).
    for w in walked.windows(2) {
        assert!(
            (w[0].sequence, w[0].shard) > (w[1].sequence, w[1].shard),
            "expected strictly descending order: {:?} then {:?}",
            w[0],
            w[1]
        );
    }
    let expected_initial: HashSet<JobId> = t1_initial
        .iter()
        .chain(t2_initial.iter())
        .copied()
        .collect();
    let walked_set: HashSet<JobId> = walked.iter().copied().collect();
    assert_eq!(walked.len(), expected_initial.len());
    assert_eq!(walked_set, expected_initial);
    for id in &created_mid_walk {
        assert!(!walked_set.contains(id), "mid-walk job leaked into walk");
    }

    // Forward read (`after=<watermark>`) returns the 2 mid-walk jobs oldest-first, omits `next_cursor`.
    let mut cur_wm = admin_wm.clone();
    let mut fwd_seen = Vec::new();
    loop {
        let resp = http_send(
            addr,
            "GET",
            &format!("/v1/sandboxes?after={cur_wm}&limit=1"),
            &[("Authorization", auth_admin)],
            "",
        );
        assert_eq!(resp.status, 200, "forward page failed: {}", resp.body);
        assert!(!resp.body.contains(r#""next_cursor""#));
        assert!(!resp.body.contains(r#""summary""#));
        assert_eq!(extract_json_u64(&resp.body, "limit"), Some(1));
        let new_wm = extract_json_str(&resp.body, "watermark").expect("forward watermark");
        let ids = extract_all_job_ids(&resp.body);
        if ids.is_empty() {
            assert_eq!(
                new_wm, cur_wm,
                "watermark should stay unchanged when caught up"
            );
            break;
        }
        assert_eq!(ids.len(), 1);
        fwd_seen.extend(ids);
        cur_wm = new_wm;
    }
    assert_eq!(fwd_seen.len(), 2);
    assert!(
        (fwd_seen[0].sequence, fwd_seen[0].shard) < (fwd_seen[1].sequence, fwd_seen[1].shard),
        "forward read must be oldest first: {fwd_seen:?}"
    );
    let fwd_set: HashSet<JobId> = fwd_seen.iter().copied().collect();
    let expected_mid: HashSet<JobId> = created_mid_walk.iter().copied().collect();
    assert_eq!(fwd_set, expected_mid);

    // Default limit (100) when `after` is passed without `limit`.
    let default_lim = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes?after={cur_wm}"),
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(default_lim.status, 200);
    assert_eq!(extract_json_u64(&default_lim.body, "limit"), Some(100));

    // HEAD on paginated requests returns 200 JSON with empty body and GET's Content-Length.
    for path in [
        "/v1/sandboxes?limit=3".to_owned(),
        format!("/v1/sandboxes?limit=3&cursor={admin_p1_cursor}"),
        format!("/v1/sandboxes?after={cur_wm}"),
    ] {
        let get_r = http_send(addr, "GET", &path, &[("Authorization", auth_admin)], "");
        let head_r = http_send(addr, "HEAD", &path, &[("Authorization", auth_admin)], "");
        assert_eq!(head_r.status, 200, "HEAD {path} failed");
        assert_eq!(head_r.header("content-type"), Some("application/json"));
        assert!(head_r.body.is_empty(), "HEAD {path} must not send a body");
        assert_eq!(
            head_r.header("content-length"),
            Some(get_r.body.len().to_string().as_str())
        );
    }

    // 3. `limit` clamping and 400 error cases.
    let clamped = http_send(
        addr,
        "GET",
        "/v1/sandboxes?limit=9999",
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(clamped.status, 200);
    assert_eq!(extract_json_u64(&clamped.body, "limit"), Some(500));

    for (path, expected_err) in [
        ("/v1/sandboxes?limit=0", "invalid_request"),
        ("/v1/sandboxes?limit=abc", "invalid_request"),
        ("/v1/sandboxes?limit=-3", "invalid_request"),
        ("/v1/sandboxes?limit=", "invalid_request"),
        ("/v1/sandboxes?state=bogus", "invalid_state"),
        ("/v1/sandboxes?limit=2&state=bogus", "invalid_state"),
        (
            &format!("/v1/sandboxes?cursor={admin_p1_cursor}&after={admin_wm}"),
            "invalid_request",
        ),
        ("/v1/sandboxes?cursor=not!valid!b64", "invalid_cursor"),
        ("/v1/sandboxes?cursor=", "invalid_cursor"),
        ("/v1/sandboxes?after=AAAA", "invalid_cursor"),
        (
            &format!("/v1/sandboxes?cursor={admin_wm}"),
            "invalid_cursor",
        ),
        (
            &format!("/v1/sandboxes?after={admin_p1_cursor}"),
            "invalid_cursor",
        ),
        (
            &format!("/v1/sandboxes?cursor={admin_p1_cursor}&state=pending"),
            "invalid_cursor",
        ),
        (
            &format!("/v1/sandboxes?after={admin_wm}&state=running"),
            "invalid_cursor",
        ),
    ] {
        let r = http_send(addr, "GET", path, &[("Authorization", auth_admin)], "");
        assert_eq!(
            r.status, 400,
            "GET {path} expected 400, got {}: {}",
            r.status, r.body
        );
        assert_eq!(
            extract_json_str(&r.body, "error").as_deref(),
            Some(expected_err),
            "GET {path} body={}",
            r.body
        );
    }

    // 4. Tenant isolation & scope binding: tenant 10 pages never contain tenant 20 jobs,
    //    and tenant 10's tokens are refused for tenant 20 and for admin.
    let t1_p1 = http_send(
        addr,
        "GET",
        "/v1/sandboxes?limit=3",
        &[("Authorization", &auth1)],
        "",
    );
    assert_eq!(t1_p1.status, 200);
    let t1_cursor = extract_json_str(&t1_p1.body, "next_cursor").expect("t1 next_cursor");
    let t1_wm = extract_json_str(&t1_p1.body, "watermark").expect("t1 watermark");

    // Walk all pages for tenant 10 and assert no tenant 20 job appears.
    let t2_set: HashSet<JobId> = t2_initial.iter().copied().collect();
    let mut t1_seen: HashSet<JobId> = extract_all_job_ids(&t1_p1.body).into_iter().collect();
    let mut t1_next = Some(t1_cursor.clone());
    while let Some(tok) = t1_next {
        let r = http_send(
            addr,
            "GET",
            &format!("/v1/sandboxes?limit=3&cursor={tok}"),
            &[("Authorization", &auth1)],
            "",
        );
        assert_eq!(r.status, 200);
        assert_eq!(
            extract_json_str(&r.body, "watermark").as_deref(),
            Some(t1_wm.as_str())
        );
        for id in extract_all_job_ids(&r.body) {
            assert!(!t2_set.contains(&id), "tenant 10 saw tenant 20 job {id:?}");
            assert!(t1_seen.insert(id));
        }
        if r.body.contains(r#""next_cursor":null"#) {
            t1_next = None;
        } else {
            t1_next = Some(extract_json_str(&r.body, "next_cursor").unwrap());
        }
    }
    let expected_t1: HashSet<JobId> = t1_initial
        .iter()
        .chain(created_mid_walk.iter())
        .copied()
        .collect();
    assert_eq!(t1_seen, expected_t1);

    // Tenant 10's cursor and watermark are refused for tenant 20 and for admin.
    for other_auth in [&auth2 as &str, auth_admin] {
        for path in [
            format!("/v1/sandboxes?cursor={t1_cursor}"),
            format!("/v1/sandboxes?after={t1_wm}"),
        ] {
            let r = http_send(addr, "GET", &path, &[("Authorization", other_auth)], "");
            assert_eq!(
                r.status, 400,
                "cross-scope {path} should be 400: {}",
                r.body
            );
            assert_eq!(
                extract_json_str(&r.body, "error").as_deref(),
                Some("invalid_cursor")
            );
        }
    }
    // Admin's cursor and watermark are refused for tenant 10.
    for path in [
        format!("/v1/sandboxes?cursor={admin_p1_cursor}"),
        format!("/v1/sandboxes?after={admin_wm}"),
    ] {
        let r = http_send(addr, "GET", &path, &[("Authorization", &auth1)], "");
        assert_eq!(
            r.status, 400,
            "admin token used by tenant should be 400: {}",
            r.body
        );
        assert_eq!(
            extract_json_str(&r.body, "error").as_deref(),
            Some("invalid_cursor")
        );
    }

    // 5. `state` filter: transition jobs into Placed, Running, and Exited states.
    let placed_id = t1_initial[0];
    let running_id = t1_initial[1];
    let exited_id = t1_initial[2];

    for jid in [placed_id, running_id, exited_id] {
        let s = jid.shard as usize;
        logs[s]
            .append_placement(
                terms[s],
                PlacementRecord::assigned(jid, 77, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
            )
            .unwrap();
    }
    logs[running_id.shard as usize].report_ready(ReadyReport {
        job_id: running_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        ready: true,
        control_endpoint: "unix:///run/fe-run.sock".into(),
        error_code: 0,
        error_message: String::new(),
    });
    logs[exited_id.shard as usize]
        .append_exit(
            terms[exited_id.shard as usize],
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: exited_id,
                reason: ExitReason::Exited,
                worker_id: 77,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1_700_000_000_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();

    for (st, expected_id) in [
        ("placed", placed_id),
        ("running", running_id),
        ("exited", exited_id),
    ] {
        let r = http_send(
            addr,
            "GET",
            &format!("/v1/sandboxes?limit=10&state={st}"),
            &[("Authorization", auth_admin)],
            "",
        );
        assert_eq!(r.status, 200, "state={st} failed: {}", r.body);
        let ids = extract_all_job_ids(&r.body);
        assert_eq!(
            ids,
            vec![expected_id],
            "state={st} returned wrong jobs: {}",
            r.body
        );
        assert!(r.body.contains(&format!(r#""state":"{st}""#)));
    }

    // Pending filter returns all remaining 11 pending jobs across pages, and a state-filtered
    // cursor is rejected if presented without `state` or with a different `state`.
    let pend_p1 = http_send(
        addr,
        "GET",
        "/v1/sandboxes?limit=5&state=pending",
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(pend_p1.status, 200);
    let pend_cur = extract_json_str(&pend_p1.body, "next_cursor").expect("pending cursor");
    let mut pend_ids = extract_all_job_ids(&pend_p1.body);
    let mut pnext = Some(pend_cur.clone());
    while let Some(tok) = pnext {
        let r = http_send(
            addr,
            "GET",
            &format!("/v1/sandboxes?limit=5&state=pending&cursor={tok}"),
            &[("Authorization", auth_admin)],
            "",
        );
        assert_eq!(r.status, 200);
        pend_ids.extend(extract_all_job_ids(&r.body));
        if r.body.contains(r#""next_cursor":null"#) {
            pnext = None;
        } else {
            pnext = Some(extract_json_str(&r.body, "next_cursor").unwrap());
        }
    }
    assert_eq!(pend_ids.len(), 11);
    for id in [placed_id, running_id, exited_id] {
        assert!(!pend_ids.contains(&id));
    }

    // Mismatched `state` with cursor -> 400 invalid_cursor.
    for path in [
        format!("/v1/sandboxes?cursor={pend_cur}"),
        format!("/v1/sandboxes?cursor={pend_cur}&state=running"),
    ] {
        let r = http_send(addr, "GET", &path, &[("Authorization", auth_admin)], "");
        assert_eq!(r.status, 400, "state mismatch on {path}: {}", r.body);
        assert_eq!(
            extract_json_str(&r.body, "error").as_deref(),
            Some("invalid_cursor")
        );
    }

    // `state=<valid>` with no other parameter keeps the unpaginated envelope with a filtered summary
    // and ascending `(shard, sequence)` order.
    let unpag_running = http_send(
        addr,
        "GET",
        "/v1/sandboxes?state=running",
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(
        unpag_running.status, 200,
        "unpag running={}",
        unpag_running.body
    );
    assert!(unpag_running.body.contains(r#""summary":{"#));
    assert!(!unpag_running.body.contains(r#""limit""#));
    assert!(!unpag_running.body.contains(r#""next_cursor""#));
    assert!(!unpag_running.body.contains(r#""watermark""#));
    assert_eq!(extract_all_job_ids(&unpag_running.body), vec![running_id]);
    assert_eq!(extract_json_u64(&unpag_running.body, "total"), Some(1));
    assert_eq!(extract_json_u64(&unpag_running.body, "running"), Some(1));
    assert_eq!(extract_json_u64(&unpag_running.body, "pending"), Some(0));
    assert_eq!(extract_json_u64(&unpag_running.body, "placed"), Some(0));
    assert_eq!(extract_json_u64(&unpag_running.body, "exited"), Some(0));

    let unpag_pending = http_send(
        addr,
        "GET",
        "/v1/sandboxes?state=pending",
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(unpag_pending.status, 200);
    assert!(unpag_pending.body.contains(r#""summary":{"#));
    assert!(!unpag_pending.body.contains(r#""limit""#));
    assert!(!unpag_pending.body.contains(r#""next_cursor""#));
    assert!(!unpag_pending.body.contains(r#""watermark""#));
    let unpag_pend_ids = extract_all_job_ids(&unpag_pending.body);
    assert_eq!(unpag_pend_ids.len(), 11);
    for w in unpag_pend_ids.windows(2) {
        assert!(
            (w[0].shard, w[0].sequence) < (w[1].shard, w[1].sequence),
            "unpaginated state=pending not sorted by (shard, sequence): {:?} then {:?}",
            w[0],
            w[1]
        );
    }
    assert_eq!(extract_json_u64(&unpag_pending.body, "total"), Some(11));
    assert_eq!(extract_json_u64(&unpag_pending.body, "pending"), Some(11));
    assert_eq!(extract_json_u64(&unpag_pending.body, "placed"), Some(0));
    assert_eq!(extract_json_u64(&unpag_pending.body, "running"), Some(0));
    assert_eq!(extract_json_u64(&unpag_pending.body, "exited"), Some(0));
}

#[test]
fn frontend_sandboxes_cursor_shard_ceiling_503_and_max_token_round_trip() {
    let mut shards = Vec::with_capacity(513);
    for sid in 0..513u16 {
        let log = SharedShardLog::new(ShardLog::in_memory(sid, LeaderTerm(1)));
        let tenant_id = if sid < 512 { 10 } else { 20 };
        let mut rid = [0u8; 16];
        rid[..2].copy_from_slice(&sid.to_le_bytes());
        rid[2] = tenant_id as u8;
        let req = JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: JobKind::Sandbox,
            runtime: JobRuntime::Rvisor,
            shape_class: 0,
            tenant_id,
            request_id: rid,
            manifest_digest: [0u8; 32],
            spec_digest: [0u8; 32],
            cpu_millis: 1000,
            memory_mib: 128,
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
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        };
        log.append_create(Some(LeaderTerm(1)), req, 1).unwrap();
        shards.push((sid, log));
    }

    let tenants = TenantRegistry::new();
    let mut t10 = TenantRecord::new(10, "max-shards-t10", TenantQuotaMode::SplitAcrossShards);
    t10.on_demand = TierQuota::unlimited();
    tenants.create_tenant(t10).unwrap();
    let key10 = tenants.issue_api_key(10, "k10").unwrap().plaintext_key;

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedMultiShard(shards),
        )
        .with_api_key(Some("admin-ceiling".into()))
        .with_tenants(tenants),
    )
    .expect("start api");
    let addr = api.local_addr();
    let auth10 = format!("Bearer {key10}");
    let auth_admin = "Bearer admin-ceiling";

    // Tenant 10 spans exactly 512 shards: page 1 succeeds and its cursor fits the HTTP request line.
    let p1 = http_send(
        addr,
        "GET",
        "/v1/sandboxes?limit=10",
        &[("Authorization", &auth10)],
        "",
    );
    assert_eq!(p1.status, 200, "512-shard p1 failed: {}", p1.body);
    let next_cur = extract_json_str(&p1.body, "next_cursor").expect("512-shard next_cursor");
    let p2 = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes?limit=10&cursor={next_cur}"),
        &[("Authorization", &auth10)],
        "",
    );
    assert_eq!(p2.status, 200, "512-shard p2 failed: {}", p2.body);
    assert_eq!(extract_all_job_ids(&p2.body).len(), 10);

    // Admin sees 513 shards: paginated request returns 503 cursor_unavailable, never an oversized token.
    let over = http_send(
        addr,
        "GET",
        "/v1/sandboxes?limit=10",
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(over.status, 503, "513-shard expected 503: {}", over.body);
    assert_eq!(over.header("content-type"), Some("application/json"));
    assert_eq!(
        extract_json_str(&over.body, "error").as_deref(),
        Some("cursor_unavailable")
    );

    // Unpaginated request still succeeds across all 513 shards.
    let unpag = http_send(
        addr,
        "GET",
        "/v1/sandboxes",
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(unpag.status, 200);
    assert_eq!(extract_json_u64(&unpag.body, "total"), Some(513));
}

#[test]
fn cli_multi_shard_flag_serves_three_shards_end_to_end() {
    let tmp = temp_dir("rvisor-m5-cli-shards");
    let addr_file = tmp.path().join("api.addr");
    let int_addr_file = tmp.path().join("api-internal.addr");
    let (_logs, servers, _cfg) = start_three_shards(None);

    let _child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-api"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--internal-listen")
            .arg("127.0.0.1:0")
            .arg("--shard")
            .arg(format!("0={}", servers[0].local_addr()))
            .arg("--shard")
            .arg(format!("1={}", servers[1].local_addr()))
            .arg("--shard")
            .arg(format!("2={}", servers[2].local_addr()))
            .arg("--batch-window-ms")
            .arg("1")
            .arg("--ready-timeout-ms")
            .arg("2000")
            .arg("--apps-domain")
            .arg("apps.cli.test")
            .arg("--api-key")
            .arg("cli-admin-key")
            .arg("--addr-file")
            .arg(&addr_file)
            .arg("--internal-addr-file")
            .arg(&int_addr_file),
    );
    let api_addr = wait_for_addr_file(&addr_file, Duration::from_secs(3));
    let int_addr = wait_for_addr_file(&int_addr_file, Duration::from_secs(3));

    assert_eq!(http_send(api_addr, "GET", "/healthz", &[], "").status, 200);

    // Create a large split-across-shards tenant via authenticated internal admin HTTP API and verify creates.
    let c_t = http_send(
        int_addr,
        "POST",
        "/internal/v1/tenants",
        &[
            ("Authorization", "Bearer cli-admin-key"),
            ("Content-Type", "application/json"),
        ],
        r#"{"tenant_id":55,"name":"cli-large","quota_mode":"split_across_shards","issue_key":true}"#,
    );
    assert_eq!(c_t.status, 201, "body={}", c_t.body);
    let key = extract_json_str(&c_t.body, "api_key").unwrap();
    let auth = format!("Bearer {key}");

    let mut shards = HashSet::new();
    for i in 1..=15u8 {
        let (hex, _) = req_id_hex(i, 7);
        let r = http_send(
            api_addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
                ("Idempotency-Key", &hex),
            ],
            "{}",
        );
        assert_eq!(r.status, 201, "body={}", r.body);
        let jid = parse_job_id_str(&extract_json_str(&r.body, "job_id").unwrap());
        shards.insert(jid.shard);
    }
    assert!(
        shards.len() >= 2,
        "CLI --shard should distribute across shards: {shards:?}"
    );

    let fe = http_send(
        api_addr,
        "GET",
        "/v1/sandboxes",
        &[("Authorization", &auth)],
        "",
    );
    assert_eq!(fe.status, 200);
    assert!(fe.body.contains(r#""total":15"#));
}

#[test]
fn security_b1_b2_b7_m2_admin_authz_unauth_hijack_self_verify_and_minors() {
    // Minor 1: ApiConfig::Debug MUST redact api_key!
    let dbg_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
    )
    .with_api_key(Some("top-secret-admin-key-999".into()));
    let dbg_str = format!("{dbg_cfg:?}");
    assert!(!dbg_str.contains("top-secret-admin-key-999"));
    assert!(dbg_str.contains("<redacted>"));

    // 1. B2: Legacy unauthenticated local mode (`--api-key` unset, 0 tenants):
    //    G1 routes keep working while admin/tenancy/ingress-lookup endpoints reject unauth with 401!
    let unauth_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let unauth_api = ApiServer::start(ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(unauth_log),
    ))
    .expect("start unauth api");
    let uaddr = unauth_api.local_addr();
    let uint_addr = unauth_api.internal_addr();

    // Legacy G1 routes continue working cleanly on public listener; internal workers on internal listener.
    assert_eq!(
        http_send(uaddr, "POST", "/v1/sandboxes", &[], "").status,
        201
    );
    assert_eq!(
        http_send(uaddr, "GET", "/v1/sandboxes", &[], "").status,
        200
    );
    assert_eq!(
        http_send(uint_addr, "GET", "/internal/v1/workers", &[], "").status,
        200
    );
    // Removed public/frontend routes return 404.
    assert_eq!(http_send(uaddr, "GET", "/v1/workers", &[], "").status, 404);
    assert_eq!(
        http_send(uaddr, "GET", "/v1/frontend/sandboxes", &[], "").status,
        404
    );
    assert_eq!(
        http_send(uaddr, "GET", "/v1/frontend/workers", &[], "").status,
        404
    );

    // Mutating admin/tenancy/ingress endpoints on internal listener MUST return 401 + WWW-Authenticate: Bearer!
    for (method, path, body) in [
        (
            "POST",
            "/internal/v1/tenants",
            r#"{"tenant_id":1,"name":"hijack","issue_key":true}"#,
        ),
        ("GET", "/internal/v1/tenants", ""),
        ("POST", "/internal/v1/tenants/1/keys", "{}"),
        (
            "GET",
            "/internal/v1/ingress/lookup?host=foo.apps.rvisor.local",
            "",
        ),
        ("GET", "/internal/v1/ingress/acme/foo.example.com/tok1", ""),
        (
            "POST",
            "/internal/v1/ingress/domains/foo.example.com/verify",
            r#"{"txt_token":"x"}"#,
        ),
        (
            "POST",
            "/internal/v1/ingress/wildcard-certs",
            r#"{"cert_chain_pem":"C","private_key":"K"}"#,
        ),
    ] {
        let resp = http_send(
            uint_addr,
            method,
            path,
            &[("Content-Type", "application/json")],
            body,
        );
        assert_eq!(
            resp.status, 401,
            "unauth {method} {path} must fail closed with 401, got {}: {}",
            resp.status, resp.body
        );
        assert_eq!(resp.header("www-authenticate"), Some("Bearer"));
    }
    drop(unauth_api);

    // 2. Authenticated multi-tenant mode: B1, B2, B7, M2, Minor 4, Minor 5.
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(1, "t1", TenantQuotaMode::HomeShard))
        .unwrap();
    tenants
        .create_tenant(TenantRecord::new(2, "t2", TenantQuotaMode::HomeShard))
        .unwrap();
    let k1 = tenants.issue_api_key(1, "k1").unwrap().plaintext_key;
    let k2 = tenants.issue_api_key(2, "k2").unwrap().plaintext_key;

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log),
        )
        .with_api_key(Some("root-admin".into()))
        .with_tenants(tenants)
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap()),
    )
    .expect("start auth api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();
    let auth1 = format!("Bearer {k1}");
    let auth2 = format!("Bearer {k2}");
    let auth_admin = "Bearer root-admin";

    // B2: Tenant cannot create tenants, mint keys even for its OWN tenant_id, or upload wildcard cert!
    assert_eq!(
        http_send(
            int_addr,
            "POST",
            "/internal/v1/tenants",
            &[
                ("Authorization", &auth1),
                ("Content-Type", "application/json"),
            ],
            r#"{"tenant_id":99,"name":"rogue"}"#,
        )
        .status,
        403
    );
    assert_eq!(
        http_send(
            int_addr,
            "POST",
            "/internal/v1/tenants/1/keys",
            &[
                ("Authorization", &auth1),
                ("Content-Type", "application/json"),
            ],
            r#"{"label":"self-mint"}"#,
        )
        .status,
        403
    );
    assert_eq!(
        http_send(
            int_addr,
            "POST",
            "/internal/v1/ingress/wildcard-certs",
            &[
                ("Authorization", &auth1),
                ("Content-Type", "application/json"),
            ],
            r#"{"cert_chain_pem":"C","private_key":"K"}"#,
        )
        .status,
        403
    );

    // Minor 5: Tenant 1 cannot pass mismatched `tenant_id: 2` when uploading a cert.
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/certs",
            &[
                ("Authorization", &auth1),
                ("Content-Type", "application/json"),
            ],
            r#"{"tenant_id":2,"cert_chain_pem":"C","private_key":"K"}"#,
        )
        .status,
        403
    );

    // Minor 4: Invalid initial `api_key` on POST /internal/v1/tenants MUST NOT leave a half-created tenant!
    let bad_key_tenant = http_send(
        int_addr,
        "POST",
        "/internal/v1/tenants",
        &[
            ("Authorization", auth_admin),
            ("Content-Type", "application/json"),
        ],
        r#"{"tenant_id":777,"name":"half-created","api_key":"bad key with space"}"#,
    );
    assert_eq!(bad_key_tenant.status, 400);
    assert_eq!(
        http_send(
            int_addr,
            "GET",
            "/internal/v1/tenants/777",
            &[("Authorization", auth_admin)],
            "",
        )
        .status,
        404,
        "invalid api_key must not leave a half-created tenant behind"
    );

    // M2: Tenant keys rejected with 403 on GET /internal/v1/workers (Admin 200); public /v1/workers is 404.
    assert_eq!(
        http_send(
            int_addr,
            "GET",
            "/internal/v1/workers",
            &[("Authorization", &auth1)],
            ""
        )
        .status,
        403
    );
    assert_eq!(
        http_send(
            int_addr,
            "GET",
            "/internal/v1/workers",
            &[("Authorization", auth_admin)],
            ""
        )
        .status,
        200
    );
    assert_eq!(
        http_send(
            addr,
            "GET",
            "/v1/workers",
            &[("Authorization", auth_admin)],
            ""
        )
        .status,
        404
    );

    // B1 & B7: Register domain & ACME challenge as Tenant 1; Tenant 1 cannot self-verify (B7),
    // and Tenant 2 gets 403 on GET /v1/ingress/lookup & GET /v1/ingress/acme/... (B1)!
    let s1 = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        "{}",
    );
    assert_eq!(s1.status, 201);
    let s1_id = extract_json_str(&s1.body, "job_id").unwrap();

    // Minor 8: Unrelated customer domain `api.customer.com` is allowed (only platform control domains blocked).
    let reg = http_send(
        addr,
        "POST",
        "/v1/ingress/domains",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"api.customer.com"}"#,
    );
    assert_eq!(reg.status, 201, "body={}", reg.body);
    let txt = extract_json_str(&reg.body, "txt_token").unwrap();

    assert_eq!(
        http_send(
            addr,
            "PUT",
            "/v1/ingress/acme/api.customer.com/tok-secret",
            &[
                ("Authorization", &auth1),
                ("Content-Type", "application/json"),
            ],
            r#"{"key_authorization":"tok-secret.thumb"}"#,
        )
        .status,
        200
    );

    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/routes",
            &[
                ("Authorization", &auth1),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"hostname":"api.customer.com","job_id":"{s1_id}","network_id":1}}"#),
        )
        .status,
        201
    );

    // B7: Tenant 1 echoing back its own txt_token gets 403 Forbidden on internal verify (and 404 on public)!
    let self_verify = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/domains/api.customer.com/verify",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        &format!(r#"{{"txt_token":"{txt}"}}"#),
    );
    assert_eq!(self_verify.status, 403);
    // Domain MUST still fail closed on admin lookup!
    assert_eq!(
        http_send(
            int_addr,
            "GET",
            "/internal/v1/ingress/lookup?host=api.customer.com",
            &[("Authorization", auth_admin)],
            "",
        )
        .status,
        403
    );

    // Admin verifies -> now resolvable by Admin only.
    assert_eq!(
        http_send(
            int_addr,
            "POST",
            "/internal/v1/ingress/domains/api.customer.com/verify",
            &[
                ("Authorization", auth_admin),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"txt_token":"{txt}"}}"#),
        )
        .status,
        200
    );
    assert_eq!(
        http_send(
            int_addr,
            "GET",
            "/internal/v1/ingress/lookup?host=api.customer.com",
            &[("Authorization", auth_admin)],
            "",
        )
        .status,
        200
    );

    // B1: Tenant 2 (and Tenant 1) MUST get 403 Forbidden on /internal/v1/ingress/lookup & /internal/v1/ingress/acme/...!
    assert_eq!(
        http_send(
            int_addr,
            "GET",
            "/internal/v1/ingress/lookup?host=api.customer.com",
            &[("Authorization", &auth2)],
            "",
        )
        .status,
        403
    );
    assert_eq!(
        http_send(
            int_addr,
            "GET",
            "/internal/v1/ingress/acme/api.customer.com/tok-secret",
            &[("Authorization", &auth2)],
            "",
        )
        .status,
        403
    );
    // Unauthenticated gets 401 on both.
    assert_eq!(
        http_send(
            int_addr,
            "GET",
            "/internal/v1/ingress/lookup?host=api.customer.com",
            &[],
            ""
        )
        .status,
        401
    );
    assert_eq!(
        http_send(
            int_addr,
            "GET",
            "/internal/v1/ingress/acme/api.customer.com/tok-secret",
            &[],
            ""
        )
        .status,
        401
    );
}

struct HomeNetworkApi {
    log: SharedShardLog,
    api: ApiServer,
    owner: String,
    other: String,
}

impl HomeNetworkApi {
    const ADMIN: &'static str = "Bearer admin-home";

    fn new() -> Self {
        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let tenants = TenantRegistry::new();
        let key = |id, name| {
            tenants
                .create_tenant(TenantRecord::new(id, name, TenantQuotaMode::HomeShard))
                .unwrap();
            format!(
                "Bearer {}",
                tenants.issue_api_key(id, name).unwrap().plaintext_key
            )
        };
        let owner = key(20, "owner");
        let other = key(2, "other");
        let api = ApiServer::start(
            ApiConfig::new(
                "127.0.0.1:0".parse().unwrap(),
                ApiBackend::EmbeddedLog(log.clone()),
            )
            .with_api_key(Some("admin-home".into()))
            .with_tenants(tenants)
            .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap()),
        )
        .unwrap();
        Self {
            log,
            api,
            owner,
            other,
        }
    }

    fn request(&self, auth: &str, method: &str, path: &str, body: &str) -> RawHttpResp {
        http_send(
            self.api.local_addr(),
            method,
            path,
            &[
                ("Authorization", auth),
                ("Content-Type", "application/json"),
            ],
            body,
        )
    }

    fn internal_request(&self, auth: &str, method: &str, path: &str, body: &str) -> RawHttpResp {
        http_send(
            self.api.internal_addr(),
            method,
            path,
            &[
                ("Authorization", auth),
                ("Content-Type", "application/json"),
            ],
            body,
        )
    }

    fn job(&self, auth: &str, placement: Option<u64>) -> JobId {
        let resp = self.request(auth, "POST", "/v1/sandboxes", "{}");
        assert_eq!(resp.status, 201, "{}", resp.body);
        let id = parse_job_id_str(&extract_json_str(&resp.body, "job_id").unwrap());
        if let Some(net) = placement {
            self.log
                .append_placement(
                    LeaderTerm(1),
                    PlacementRecord::assigned(id, 1, Attempt(1), PlacementEpoch(1), net, 0, 1_000),
                )
                .unwrap();
        }
        id
    }

    fn lookup_alias(&self, network: u64, alias: &str) -> RawHttpResp {
        self.internal_request(
            Self::ADMIN,
            "GET",
            &format!("/internal/v1/aliases?network_id={network}&alias={alias}"),
            "",
        )
    }
}

#[test]
fn home_network_alias_defaults_and_ownership() {
    let h = HomeNetworkApi::new();
    for (placement, home) in [(None, 1), (Some(2), 2)] {
        let id = h.job(&h.owner, placement);
        for auth in [&*h.owner, HomeNetworkApi::ADMIN] {
            let resp = h.internal_request(
                auth,
                "PUT",
                "/internal/v1/aliases/web",
                &format!(r#"{{"tenant_id":20,"job_id":"{id}"}}"#),
            );
            assert_eq!(resp.status, 200, "{}", resp.body);
            assert_eq!(extract_json_u64(&resp.body, "network_id"), Some(home));
        }
        // Public alias route omits network_id cleanly.
        let pub_resp = h.request(
            &h.owner,
            "PUT",
            "/v1/aliases/web",
            &format!(r#"{{"job_id":"{id}"}}"#),
        );
        assert_eq!(pub_resp.status, 200, "{}", pub_resp.body);
        assert!(!pub_resp.body.contains("network_id"), "{}", pub_resp.body);

        let foreign = h.internal_request(
            &h.other,
            "PUT",
            "/internal/v1/aliases/web",
            &format!(r#"{{"job_id":"{id}","network_id":{home}}}"#),
        );
        assert_eq!(foreign.status, 404);
        let wrong = h.internal_request(
            &h.owner,
            "PUT",
            "/internal/v1/aliases/web",
            &format!(r#"{{"job_id":"{id}","network_id":99}}"#),
        );
        assert_eq!(wrong.status, 403);
        let mesh = rvisor_protocol::MESH_ID_BIT | 99;
        let named = h.internal_request(
            HomeNetworkApi::ADMIN,
            "PUT",
            "/internal/v1/aliases/mesh-web",
            &format!(r#"{{"tenant_id":20,"job_id":"{id}","network_id":{mesh}}}"#),
        );
        assert_eq!(named.status, 200, "{}", named.body);
        assert_eq!(extract_json_u64(&named.body, "network_id"), Some(mesh));
    }
}

#[test]
fn tenant_cannot_bind_a_mesh_alias_for_its_own_job() {
    let h = HomeNetworkApi::new();
    let job = h.job(&h.owner, None);
    let mesh = rvisor_protocol::MESH_ID_BIT | 42;
    let int_alias = "/internal/v1/aliases/web";
    let body = format!(r#"{{"job_id":"{job}","network_id":{mesh}}}"#);

    assert_eq!(
        h.internal_request(&h.owner, "PUT", int_alias, &body).status,
        403,
        "a tenant cannot bind a mesh alias for its own job"
    );
    assert_eq!(h.lookup_alias(mesh, "web").status, 404);
    assert_eq!(
        h.request(&h.owner, "GET", "/v1/aliases/web", "").status,
        404
    );
    assert_eq!(
        h.internal_request(HomeNetworkApi::ADMIN, "PUT", int_alias, &body)
            .status,
        200
    );
    let resolved = h.lookup_alias(mesh, "web");
    assert_eq!(resolved.status, 200);
    assert_eq!(
        extract_json_str(&resolved.body, "job_id"),
        Some(job.to_string())
    );
}

#[test]
fn home_network_single_job_ingress_defaults_and_ownership() {
    let h = HomeNetworkApi::new();
    for (placement, home) in [(Some(1), 1), (None, 2)] {
        let id = h.job(&h.owner, placement);
        let route = |auth: &str, network: &str| {
            h.internal_request(auth, "POST", "/internal/v1/ingress/routes", &format!(r#"{{"tenant_id":20,"hostname":"web.apps.rvisor.local","target":{{"kind":"single_job","job_id":"{id}"{network}}}}}"#))
        };
        for auth in [&*h.owner, HomeNetworkApi::ADMIN] {
            let resp = route(auth, "");
            assert_eq!(resp.status, 201, "{}", resp.body);
            assert_eq!(extract_json_u64(&resp.body, "network_id"), Some(home));
        }
        assert_eq!(
            route(&h.owner, &format!(r#","network_id":{home}"#)).status,
            201
        );
        assert_eq!(route(&h.owner, r#","network_id":99"#).status, 403);
        let explicit = route(HomeNetworkApi::ADMIN, r#","network_id":99"#);
        assert_eq!(explicit.status, 201, "{}", explicit.body);
        assert_eq!(extract_json_u64(&explicit.body, "network_id"), Some(99));
        let stored = h.internal_request(
            HomeNetworkApi::ADMIN,
            "GET",
            "/internal/v1/ingress/lookup?host=web.apps.rvisor.local",
            "",
        );
        assert_eq!(stored.status, 200, "{}", stored.body);
        assert!(
            !stored.body.contains("network_id"),
            "hostname lookup must omit network_id: {}",
            stored.body
        );
        let foreign = h.request(
            &h.other,
            "POST",
            "/v1/ingress/routes",
            &format!(
                r#"{{"hostname":"other.apps.rvisor.local","job_id":"{id}","network_id":{home}}}"#
            ),
        );
        assert_eq!(foreign.status, 404);
    }
}

#[test]
fn home_network_alias_cannot_name_another_job() {
    let h = HomeNetworkApi::new();
    let target = h.job(&h.owner, None);
    let private = h.job(&h.owner, Some(2));
    let pending = h.job(&h.owner, None);
    for network in [private, pending] {
        let id = network.private_network_id().unwrap();
        let resp = h.internal_request(
            HomeNetworkApi::ADMIN,
            "PUT",
            "/internal/v1/aliases/other",
            &format!(r#"{{"tenant_id":20,"job_id":"{target}","network_id":{id}}}"#),
        );
        assert_eq!(resp.status, 403, "{}", resp.body);
        assert_eq!(h.api.aliases().lookup_by_network(id, "other"), None);
    }
}

#[test]
fn admin_alias_belongs_to_the_job_tenant() {
    let h = HomeNetworkApi::new();
    let job = h.job(&h.owner, Some(1));
    let body = format!(r#"{{"job_id":"{job}"}}"#);
    let put = h.request(HomeNetworkApi::ADMIN, "PUT", "/v1/aliases/web", &body);
    assert_eq!(put.status, 200, "{}", put.body);
    let read = h.request(&h.owner, "GET", "/v1/aliases/web", "");
    assert_eq!(read.status, 200, "{}", read.body);
    assert_eq!(
        h.request(&h.owner, "PUT", "/v1/aliases/other", &body)
            .status,
        200
    );
    let home = job.private_network_id().unwrap();
    let mesh = rvisor_protocol::MESH_ID_BIT | 99;
    let named = h.internal_request(
        HomeNetworkApi::ADMIN,
        "PUT",
        "/internal/v1/aliases/shared",
        &format!(r#"{{"job_id":"{job}","network_id":{mesh}}}"#),
    );
    assert_eq!(named.status, 200, "{}", named.body);
    for (network, alias) in [(home, "web"), (mesh, "shared")] {
        let lookup = h.lookup_alias(network, alias);
        assert_eq!(lookup.status, 200, "{}", lookup.body);
        assert_eq!(extract_json_u64(&lookup.body, "tenant_id"), Some(20));
        assert_eq!(
            extract_json_str(&lookup.body, "job_id"),
            Some(job.to_string())
        );
    }
}

#[test]
fn alias_refuses_conflicting_tenant_selectors() {
    let h = HomeNetworkApi::new();
    let job = h.job(&h.owner, None);
    for auth in [HomeNetworkApi::ADMIN, &h.owner] {
        for (query, body) in [
            ("", r#","tenant_id":2"#),
            ("?tenant_id=2", ""),
            ("?tenant_id=2", r#","tenant_id":20"#),
        ] {
            let resp = h.request(
                auth,
                "PUT",
                &format!("/v1/aliases/web{query}"),
                &format!(r#"{{"job_id":"{job}"{body}}}"#),
            );
            assert_eq!(resp.status, 403, "{}", resp.body);
        }
    }
    assert!(
        h.api
            .aliases()
            .lookup_by_network(job.private_network_id().unwrap(), "web")
            .is_none()
    );
}

#[test]
fn admin_alias_requires_an_existing_job() {
    let h = HomeNetworkApi::new();
    let missing = JobId::new(0, 42);
    let resp = h.request(
        HomeNetworkApi::ADMIN,
        "PUT",
        "/v1/aliases/web",
        &format!(r#"{{"job_id":"{missing}"}}"#),
    );
    assert_eq!(resp.status, 404, "{}", resp.body);
}

#[test]
fn incompatible_placement_refused_on_every_home_network_route() {
    let h = HomeNetworkApi::new();
    for placement in [0, 99] {
        let job = h.job(&h.owner, Some(placement));
        let alias = format!(r#"{{"job_id":"{job}"}}"#);
        let single = format!(r#"{{"hostname":"one.apps.rvisor.local","job_id":"{job}"}}"#);
        let pool = format!(
            r#"{{"hostname":"pool.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"pool","replicas":[{{"job_id":"{job}","port":80}}]}}}}"#
        );
        for (method, path, body) in [
            ("PUT", "/v1/aliases/web", alias),
            ("POST", "/v1/ingress/routes", single),
            ("POST", "/v1/ingress/routes", pool),
        ] {
            let resp = h.request(&h.owner, method, path, &body);

            assert_eq!(resp.status, 409, "{placement} {path} {}", resp.body);
            assert_eq!(
                extract_json_str(&resp.body, "error").as_deref(),
                Some("incompatible_placement")
            );
            assert!(resp.body.contains("recreate"), "{}", resp.body);
        }
    }
}

#[test]
fn tenant_pool_accepts_pending_and_privately_placed_replicas() {
    let h = HomeNetworkApi::new();
    let a = h.job(&h.owner, None);
    let b = h.job(&h.owner, None);
    let publish = |network| {
        h.request(&h.owner, "POST", "/v1/ingress/routes", &format!(r#"{{"hostname":"pool.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"pool"{network},"replicas":[{{"job_id":"{a}","port":80}},{{"job_id":"{b}","port":80}}]}}}}"#))
    };
    let pending = publish("");
    assert_eq!(pending.status, 201, "{}", pending.body);
    for job in [a, b] {
        h.log
            .append_placement(
                LeaderTerm(1),
                PlacementRecord::assigned(
                    job,
                    1,
                    Attempt(1),
                    PlacementEpoch(1),
                    job.private_network_id().unwrap(),
                    0,
                    1000,
                ),
            )
            .unwrap();
    }
    let placed = publish("");
    assert_eq!(placed.status, 201, "{}", placed.body);
    assert!(!placed.body.contains("network_id"), "{}", placed.body);
    // `network_id` is ignored on replica_pool writes (#2329).
    let with_ignored_net = publish(r#","network_id":2"#);
    assert_eq!(with_ignored_net.status, 201, "{}", with_ignored_net.body);
    assert!(
        !with_ignored_net.body.contains("network_id"),
        "{}",
        with_ignored_net.body
    );
}

#[test]
fn mesh_aliases_keep_one_owner_until_the_last_name_is_removed() {
    let h = HomeNetworkApi::new();
    let first = h.job(&h.other, None);
    let second = h.job(&h.owner, None);
    let mesh = rvisor_protocol::MESH_ID_BIT | 42;
    let put = |tenant, job, name| {
        h.internal_request(
            HomeNetworkApi::ADMIN,
            "PUT",
            &format!("/internal/v1/aliases/{name}"),
            &format!(r#"{{"tenant_id":{tenant},"job_id":"{job}","network_id":{mesh}}}"#),
        )
    };
    assert_eq!(put(2, first, "db").status, 200);
    for name in ["unused", "db"] {
        let denied = put(20, second, name);
        assert_eq!(denied.status, 403, "{}", denied.body);
        assert!(denied.body.contains("belongs to another tenant"));
    }
    assert_eq!(h.request(&h.owner, "GET", "/v1/aliases/db", "").status, 404);
    assert_eq!(
        h.request(&h.owner, "DELETE", "/v1/aliases/db", "").status,
        404
    );
    assert_eq!(
        h.api.aliases().lookup_by_network_owner(mesh, "db"),
        Some((2, first))
    );
    assert_eq!(h.api.aliases().lookup_by_network(mesh, "unused"), None);
    assert_eq!(
        h.request(&h.other, "DELETE", "/v1/aliases/db", "").status,
        200
    );
    assert_eq!(put(20, second, "db").status, 200);
    assert_eq!(
        h.api.aliases().lookup_by_network_owner(mesh, "db"),
        Some((20, second))
    );
}

#[test]
fn mesh_sibling_survives_delete_and_rebinding_the_last_name_releases_the_mesh() {
    let h = HomeNetworkApi::new();
    let db = h.job(&h.owner, None);
    let web = h.job(&h.owner, None);
    let other = h.job(&h.other, None);
    let mesh = rvisor_protocol::MESH_ID_BIT | 42;
    let home = web.private_network_id().unwrap();
    let bind = |name, job, network| {
        h.internal_request(
            HomeNetworkApi::ADMIN,
            "PUT",
            &format!("/internal/v1/aliases/{name}"),
            &format!(r#"{{"job_id":"{job}","network_id":{network}}}"#),
        )
        .status
    };

    assert_eq!(bind("db", db, mesh), 200);
    assert_eq!(bind("web", web, mesh), 200);
    assert_eq!(
        h.request(&h.owner, "DELETE", "/v1/aliases/db", "").status,
        200
    );
    let sibling = h.lookup_alias(mesh, "web");
    assert_eq!(
        sibling.status, 200,
        "deleting one mesh alias must leave its sibling resolvable"
    );
    assert_eq!(
        extract_json_str(&sibling.body, "job_id"),
        Some(web.to_string())
    );
    assert_eq!(
        bind("other", other, mesh),
        403,
        "a remaining alias keeps the mesh owned"
    );

    assert_eq!(bind("db", db, mesh), 200);
    assert_eq!(bind("db", db, db.private_network_id().unwrap()), 200);
    let sibling = h.lookup_alias(mesh, "web");
    assert_eq!(
        extract_json_str(&sibling.body, "job_id"),
        Some(web.to_string()),
        "rebinding one mesh alias must leave its sibling resolvable"
    );
    assert_eq!(bind("web", web, home), 200);
    assert_eq!(
        bind("other", other, mesh),
        200,
        "rebinding the last alias must release the mesh for another tenant"
    );
    assert_eq!(h.lookup_alias(mesh, "web").status, 404);
    let rebound = h.lookup_alias(home, "web");
    assert_eq!(rebound.status, 200);
    assert_eq!(
        extract_json_str(&rebound.body, "job_id"),
        Some(web.to_string())
    );
}

#[test]
fn security_b3_b4_ingress_route_and_alias_ownership_fail_closed() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(10, "alpha", TenantQuotaMode::HomeShard))
        .unwrap();
    tenants
        .create_tenant(TenantRecord::new(20, "beta", TenantQuotaMode::HomeShard))
        .unwrap();
    let ka = tenants.issue_api_key(10, "ka").unwrap().plaintext_key;
    let kb = tenants.issue_api_key(20, "kb").unwrap().plaintext_key;

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log.clone()),
        )
        .with_api_key(Some("admin-b34".into()))
        .with_tenants(tenants)
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap()),
    )
    .expect("start api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();
    let auth_a = format!("Bearer {ka}");
    let auth_b = format!("Bearer {kb}");

    let a_resp = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        "{}",
    );
    assert_eq!(a_resp.status, 201);
    let a_id_str = extract_json_str(&a_resp.body, "job_id").unwrap();
    let a_id = parse_job_id_str(&a_id_str);
    let a_network = a_id.private_network_id().unwrap();
    shared_log
        .append_placement(
            LeaderTerm(1),
            PlacementRecord::assigned(a_id, 1, Attempt(1), PlacementEpoch(1), a_network, 0, 1_000),
        )
        .unwrap();

    let b_resp = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_b),
            ("Content-Type", "application/json"),
        ],
        "{}",
    );
    assert_eq!(b_resp.status, 201);
    let b_id_str = extract_json_str(&b_resp.body, "job_id").unwrap();

    // B3: Tenant B CANNOT point an ingress route at Tenant A's job, a nonexistent job,
    //     a mismatched network_id, or a ReplicaPool containing even one foreign job!
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/routes",
            &[
                ("Authorization", &auth_b),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"hostname":"hijack1.apps.rvisor.local","job_id":"{a_id_str}","network_id":{a_network}}}"#),
        )
        .status,
        404
    );
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/routes",
            &[
                ("Authorization", &auth_b),
                ("Content-Type", "application/json"),
            ],
            r#"{"hostname":"hijack2.apps.rvisor.local","job_id":"job-00000000000000z7","network_id":20}"#,
        )
        .status,
        404
    );
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/routes",
            &[
                ("Authorization", &auth_b),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"hostname":"hijack3.apps.rvisor.local","job_id":"{b_id_str}","network_id":{a_network}}}"#),
        )
        .status,
        403
    );
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/routes",
            &[
                ("Authorization", &auth_b),
                ("Content-Type", "application/json"),
            ],
            &format!(
                r#"{{
                    "hostname": "hijack4.apps.rvisor.local",
                    "target": {{
                        "kind": "replica_pool",
                        "service_id": "mix",
                        "network_id": 20,
                        "replicas": [
                            {{"job_id": "{b_id_str}", "port": 80}},
                            {{"job_id": "{a_id_str}", "port": 80}}
                        ]
                    }}
                }}"#
            ),
        )
        .status,
        404
    );
    // Tenant A's own route targeting a_job on its placed home network succeeds!
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/routes",
            &[
                ("Authorization", &auth_a),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"hostname":"legit.apps.rvisor.local","job_id":"{a_id_str}","network_id":{a_network}}}"#),
        )
        .status,
        201
    );

    // B4: Tenant A binds internal DNS alias "db" -> a_job on home network.
    assert_eq!(
        http_send(
            addr,
            "PUT",
            "/v1/aliases/db",
            &[
                ("Authorization", &auth_a),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"job_id":"{a_id_str}","network_id":{a_network}}}"#),
        )
        .status,
        200
    );
    assert_eq!(api.aliases().lookup_by_network(a_network, "db"), Some(a_id));

    // Tenant B CANNOT alias nonexistent job, foreign job, or Tenant A's home network!
    assert_eq!(
        http_send(
            addr,
            "PUT",
            "/v1/aliases/db",
            &[
                ("Authorization", &auth_b),
                ("Content-Type", "application/json"),
            ],
            r#"{"job_id":"job-00000000000000z7","network_id":20}"#,
        )
        .status,
        404
    );
    assert_eq!(
        http_send(
            addr,
            "PUT",
            "/v1/aliases/db",
            &[
                ("Authorization", &auth_b),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"job_id":"{a_id_str}","network_id":{a_network}}}"#),
        )
        .status,
        404
    );
    assert_eq!(
        http_send(
            int_addr,
            "PUT",
            "/internal/v1/aliases/db",
            &[
                ("Authorization", &auth_b),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"job_id":"{b_id_str}","network_id":{a_network}}}"#),
        )
        .status,
        403
    );
    // Direct store-level B4 defense-in-depth: cross-tenant network hijack rejected with Forbidden!
    assert!(matches!(
        api.aliases().set(20, a_network, "db", a_id),
        Err(DirectoryError::Forbidden(reason)) if reason.contains("belongs to another tenant")
    ));
    // Tenant A's internal DNS binding MUST remain completely intact!
    assert_eq!(api.aliases().lookup_by_network(a_network, "db"), Some(a_id));
}

#[test]
fn security_b5_fail_closed_resume_and_cross_tenant_request_id_isolation() {
    use rvisor_protocol::{
        AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, JobCreateRequest,
        JobKind, JobTier, PreemptionOutcome,
    };

    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(10, "alpha", TenantQuotaMode::HomeShard))
        .unwrap();
    tenants
        .create_tenant(TenantRecord::new(20, "beta", TenantQuotaMode::HomeShard))
        .unwrap();
    let ka = tenants.issue_api_key(10, "ka").unwrap().plaintext_key;
    let kb = tenants.issue_api_key(20, "kb").unwrap().plaintext_key;

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log.clone()),
        )
        .with_api_key(Some("admin-b5".into()))
        .with_tenants(tenants),
    )
    .expect("start api");
    let addr = api.local_addr();
    let auth_a = format!("Bearer {ka}");
    let auth_b = format!("Bearer {kb}");

    // 1. Cross-tenant identical `Idempotency-Key`: Tenant A and Tenant B submit the EXACT SAME
    //    `Idempotency-Key` on the same shard -> domain separation prevents collision/leak!
    let (shared_req_hex, _) = req_id_hex(7, 77);
    let a_create = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", &shared_req_hex),
        ],
        "{}",
    );
    assert_eq!(a_create.status, 201, "body={}", a_create.body);
    let a_job_str = extract_json_str(&a_create.body, "job_id").unwrap();
    let a_job = parse_job_id_str(&a_job_str);

    let b_create = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_b),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", &shared_req_hex),
        ],
        "{}",
    );
    assert_eq!(
        b_create.status, 201,
        "Tenant B must get its own job, never Tenant A's deduplicated job: {}",
        b_create.body
    );
    let b_job_str = extract_json_str(&b_create.body, "job_id").unwrap();
    assert_ne!(
        b_job_str, a_job_str,
        "Tenant B MUST NOT receive Tenant A's JobId"
    );

    // Tenant B retrying the same Idempotency-Key deduplicates to Tenant B's OWN job (200 OK).
    let b_retry = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_b),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", &shared_req_hex),
        ],
        "{}",
    );
    assert_eq!(b_retry.status, 200);
    assert_eq!(extract_json_str(&b_retry.body, "job_id"), Some(b_job_str));

    // 2. Defense-in-depth B5 check: even if a foreign job owned by Tenant 10 somehow ALREADY
    //    exists in ShardLog under the exact scoped RequestId that Tenant 20 will compute,
    //    the API verifies ownership on `outcome.deduplicated` and returns 409 without leaking!
    let (collide_hex, _) = req_id_hex(9, 99);
    // First discover the exact scoped RequestId Tenant 20 produces by observing a create?
    // Even simpler: compute SHA-256("rvisor-tenant-req-v1\0" || 20u64.to_le_bytes() || raw)
    // by creating a temp job via Tenant 20 on a throwaway request, OR look up Tenant B's first
    // job's stored scoped request_id in `shared_log`!
    // Wait: let's insert a Tenant 10 job using Tenant 20's scoped request_id for `shared_req_hex`
    // on a fresh API/log where Tenant 20 hasn't submitted `shared_req_hex` yet!
    let b_stored_scoped_req_id = shared_log
        .query_job(parse_job_id_str(
            &extract_json_str(&b_create.body, "job_id").unwrap(),
        ))
        .create_request
        .unwrap()
        .request_id;
    let collide_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let foreign_job = collide_log
        .append_create(
            Some(LeaderTerm(1)),
            JobCreateRequest {
                gpu_count: 0,
                gpu_kind: rvisor_protocol::GpuKind::ANY,
                record_version: RECORD_VERSION,
                blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                kind: JobKind::Sandbox,
                runtime: rvisor_protocol::JobRuntime::Rvisor,
                shape_class: 0,
                tenant_id: 10, // Owned by Tenant 10!
                request_id: b_stored_scoped_req_id,
                manifest_digest: [0u8; 32],
                spec_digest: [0u8; 32],
                cpu_millis: 1000,
                memory_mib: 512,
                deadline_unix_ms: u64::MAX / 2,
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
                environment_id: 0,
                mesh_ids: [0; 4],
                attribution_id: [0; 16],
                origin_request_id: [0; 16],
            },
            1_000,
        )
        .unwrap();
    let tenants2 = TenantRegistry::new();
    tenants2
        .create_tenant(TenantRecord::new(20, "beta2", TenantQuotaMode::HomeShard))
        .unwrap();
    let kb2 = tenants2.issue_api_key(20, "kb2").unwrap().plaintext_key;
    let api_collide = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(collide_log),
        )
        .with_api_key(Some("admin-c".into()))
        .with_tenants(tenants2),
    )
    .expect("start collide api");
    let collide_resp = http_send(
        api_collide.local_addr(),
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &format!("Bearer {kb2}")),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", &shared_req_hex),
        ],
        "{}",
    );
    assert_eq!(
        collide_resp.status, 409,
        "cross-tenant dedup collision MUST return 409 without leaking foreign job: {}",
        collide_resp.body
    );
    assert!(
        collide_resp
            .body
            .contains(r#""error":"request_id_conflict""#)
    );
    let foreign_str = format!("{}", foreign_job.job_id);
    assert!(
        !collide_resp.body.contains(&foreign_str),
        "409 conflict body MUST NOT leak foreign JobId: {}",
        collide_resp.body
    );
    drop(api_collide);

    // 3. Fail-closed Resume hijack prevention (B5):
    //    Place and exit Tenant A's job, then Tenant B tries `mode: "resume"` -> 404!
    shared_log
        .append_placement(
            LeaderTerm(1),
            PlacementRecord::assigned(a_job, 1, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
        )
        .unwrap();
    shared_log
        .append_exit(
            LeaderTerm(1),
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: a_job,
                reason: ExitReason::Exited,
                worker_id: 1,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1_700_000_000_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();

    let hijack_resume = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{a_job_str}/resume"),
        &[
            ("Authorization", &auth_b),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", &collide_hex),
        ],
        "{}",
    );
    assert_eq!(
        hijack_resume.status, 404,
        "Tenant B must not resume Tenant A's job: {}",
        hijack_resume.body
    );

    // 4. Unreachable shard during Tenant Resume MUST fail closed with 503 (never fall through)!
    let dead_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);
    let tenants_dead = TenantRegistry::new();
    tenants_dead
        .create_tenant(TenantRecord::new(
            20,
            "beta-dead",
            TenantQuotaMode::HomeShard,
        ))
        .unwrap();
    let kb_dead = tenants_dead.issue_api_key(20, "kd").unwrap().plaintext_key;
    let api_dead = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::MultiShard(
                MultiShardConfig::new(vec![ShardEndpoint::single(0, dead_addr)])
                    .with_rpc_timeout(Duration::from_millis(200))
                    .with_max_leader_retries(0),
            ),
        )
        .with_api_key(Some("admin-dead".into()))
        .with_tenants(tenants_dead),
    )
    .expect("start dead-shard api");
    let resume_503 = http_send(
        api_dead.local_addr(),
        "POST",
        "/v1/sandboxes/job-0000000000000001/resume",
        &[
            ("Authorization", &format!("Bearer {kb_dead}")),
            ("Content-Type", "application/json"),
        ],
        "{}",
    );
    assert_eq!(
        resume_503.status, 503,
        "unreachable shard on tenant resume must fail closed with 503: {}",
        resume_503.body
    );
}

#[test]
fn security_b6_cross_tenant_private_key_isolation_after_domain_transfer() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(1, "t-a", TenantQuotaMode::HomeShard))
        .unwrap();
    tenants
        .create_tenant(TenantRecord::new(2, "t-b", TenantQuotaMode::HomeShard))
        .unwrap();
    let ka = tenants.issue_api_key(1, "ka").unwrap().plaintext_key;
    let kb = tenants.issue_api_key(2, "kb").unwrap().plaintext_key;

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log),
        )
        .with_api_key(Some("admin-b6".into()))
        .with_tenants(tenants)
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap()),
    )
    .expect("start api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();
    let auth_a = format!("Bearer {ka}");
    let auth_b = format!("Bearer {kb}");
    let auth_admin = "Bearer admin-b6";

    let job_a = extract_json_str(
        &http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &auth_a),
                ("Content-Type", "application/json"),
            ],
            "{}",
        )
        .body,
        "job_id",
    )
    .unwrap();
    let job_b = extract_json_str(
        &http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &auth_b),
                ("Content-Type", "application/json"),
            ],
            "{}",
        )
        .body,
        "job_id",
    )
    .unwrap();

    // 1. Tenant A registers, Admin verifies, Tenant A uploads cert + route -> signer gets Tenant A's key.
    let reg_a = http_send(
        addr,
        "POST",
        "/v1/ingress/domains",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"handoff.example.org"}"#,
    );
    assert_eq!(reg_a.status, 201);
    let txt_a = extract_json_str(&reg_a.body, "txt_token").unwrap();
    assert_eq!(
        http_send(
            int_addr,
            "POST",
            "/internal/v1/ingress/domains/handoff.example.org/verify",
            &[
                ("Authorization", auth_admin),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"txt_token":"{txt_a}"}}"#),
        )
        .status,
        200
    );
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/certs",
            &[
                ("Authorization", &auth_a),
                ("Content-Type", "application/json"),
            ],
            r#"{"hostname":"handoff.example.org","cert_chain_pem":"CERT-A","private_key":"TENANT-A-PRIVATE-KEY"}"#,
        )
        .status,
        201
    );
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/routes",
            &[
                ("Authorization", &auth_a),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"hostname":"handoff.example.org","job_id":"{job_a}","network_id":1}}"#),
        )
        .status,
        201
    );
    let mat_a = api
        .certs()
        .fetch_for_sni_signer(true, api.ingress(), "handoff.example.org")
        .expect("signer fetch for Tenant A");
    assert_eq!(mat_a.private_key.as_bytes(), b"TENANT-A-PRIVATE-KEY");

    // 2. Tenant A revokes domain -> Tenant B registers, Admin verifies, Tenant B creates route WITHOUT uploading cert yet.
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/domains/handoff.example.org/revoke",
            &[("Authorization", &auth_a)],
            "",
        )
        .status,
        200
    );
    let reg_b = http_send(
        addr,
        "POST",
        "/v1/ingress/domains",
        &[
            ("Authorization", &auth_b),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"handoff.example.org"}"#,
    );
    assert_eq!(reg_b.status, 201);
    let txt_b = extract_json_str(&reg_b.body, "txt_token").unwrap();
    assert_eq!(
        http_send(
            int_addr,
            "POST",
            "/internal/v1/ingress/domains/handoff.example.org/verify",
            &[
                ("Authorization", auth_admin),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"txt_token":"{txt_b}"}}"#),
        )
        .status,
        200
    );
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/routes",
            &[
                ("Authorization", &auth_b),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"hostname":"handoff.example.org","job_id":"{job_b}","network_id":2}}"#),
        )
        .status,
        201
    );

    // B6: Signer lookup MUST NOT return Tenant A's private key!
    assert_eq!(
        api.certs()
            .fetch_for_sni_signer(true, api.ingress(), "handoff.example.org"),
        Err(DirectoryError::CertificateNotFound {
            tenant_id: 2,
            cert_id: 0,
        })
    );

    // 3. After Tenant B uploads its own cert, signer returns Tenant B's key cleanly.
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/certs",
            &[
                ("Authorization", &auth_b),
                ("Content-Type", "application/json"),
            ],
            r#"{"hostname":"handoff.example.org","cert_chain_pem":"CERT-B","private_key":"TENANT-B-PRIVATE-KEY"}"#,
        )
        .status,
        201
    );
    let mat_b = api
        .certs()
        .fetch_for_sni_signer(true, api.ingress(), "handoff.example.org")
        .expect("signer fetch for Tenant B");
    assert_eq!(mat_b.private_key.as_bytes(), b"TENANT-B-PRIVATE-KEY");
}

#[test]
fn security_b8_concurrent_reconcile_and_m1_exhausted_not_leader_returns_503() {
    use rvisor_infra_log::rpc::{ControlMessage, read_control_frame, write_control_frame};

    // 1. M1: Exhausted `NotLeader` from shard MUST return HTTP 503 (`leader_unavailable`), NEVER 400!
    let follower_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock follower");
    let follower_addr = follower_listener.local_addr().unwrap();
    let stop_f = Arc::new(AtomicBool::new(false));
    let stop_fc = Arc::clone(&stop_f);
    let f_thread = thread::spawn(move || {
        let _ = follower_listener.set_nonblocking(true);
        while !stop_fc.load(Ordering::Acquire) {
            match follower_listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    while let Ok((hdr, _)) = read_control_frame(&mut stream) {
                        let reply = ControlMessage::AppendCreateReply {
                            outcome: None,
                            error: Some("NotLeader: no leader elected".to_owned()),
                        };
                        let _ = write_control_frame(&mut stream, hdr.correlation_id, &reply);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let api_nl = ApiServer::start(ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::MultiShard(
            MultiShardConfig::new(vec![ShardEndpoint::single(0, follower_addr)])
                .with_batch_window(Duration::from_micros(100))
                .with_max_leader_retries(1)
                .with_retry_backoff(Duration::from_millis(2)),
        ),
    ))
    .expect("start not-leader api");

    let nl_resp = http_send(
        api_nl.local_addr(),
        "POST",
        "/v1/sandboxes",
        &[("Content-Type", "application/json")],
        "{}",
    );
    assert_eq!(
        nl_resp.status, 503,
        "exhausted NotLeader MUST return 503, never 400: {}",
        nl_resp.body
    );
    assert!(nl_resp.body.contains(r#""error":"service_unavailable""#));
    stop_f.store(true, Ordering::Release);
    drop(api_nl);
    let _ = f_thread.join();

    // 2. B8: Hammer concurrent GET /v1/tenants/10/quotas (reconcile_all_shards) while Tenant 10
    //    creates sandboxes up to max_concurrent_jobs = 2 -> NEVER allows >2 live jobs!
    let (_logs, _servers, ms_cfg) = start_three_shards(None);
    let tenants = TenantRegistry::new();
    let mut rec = TenantRecord::new(10, "aba-http", TenantQuotaMode::HomeShard);
    rec.on_demand = TierQuota {
        max_concurrent_jobs: 2,
        max_create_rate_per_sec: 1000,
        burst_override: None,
        max_memory_mib: 4096,
    };
    tenants.create_tenant(rec).unwrap();
    let key = tenants.issue_api_key(10, "k").unwrap().plaintext_key;
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::MultiShard(ms_cfg),
        )
        .with_api_key(Some("admin-b8".into()))
        .with_tenants(tenants),
    )
    .expect("start aba api");
    let addr = api.local_addr();
    let auth_hdr = format!("Bearer {key}");

    let stop_reconciler = Arc::new(AtomicBool::new(false));
    let stop_rc = Arc::clone(&stop_reconciler);
    let auth_rc = auth_hdr.clone();
    let reconciler = thread::spawn(move || {
        while !stop_rc.load(Ordering::Acquire) {
            let _ = http_send(
                addr,
                "GET",
                "/v1/quotas",
                &[("Authorization", &auth_rc)],
                "",
            );
        }
    });

    let mut created = 0usize;
    let mut denied = 0usize;
    for i in 1..=8u8 {
        let (hex, _) = req_id_hex(i, 42);
        let r = http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &auth_hdr),
                ("Content-Type", "application/json"),
                ("Idempotency-Key", &hex),
            ],
            r#"{"tier":"on-demand","ram_mib":256}"#,
        );
        match r.status {
            201 => created += 1,
            403 => denied += 1,
            other => panic!("unexpected status {other}: {}", r.body),
        }
    }
    stop_reconciler.store(true, Ordering::Release);
    let _ = reconciler.join();

    assert_eq!(created, 2, "must create exactly 2 jobs under quota=2");
    assert_eq!(denied, 6, "remaining 6 creates must be denied with 403");
}

// ============================================================================
// Issue #105 & #12 Internal Ingress, Wakeup, Cert Fetch, Sign & Alias Endpoints
// ============================================================================

fn test_b64_encode(input: &[u8]) -> String {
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
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn test_b64_decode(input: &str) -> Vec<u8> {
    let val = |b: u8| -> u32 {
        match b {
            b'A'..=b'Z' => u32::from(b - b'A'),
            b'a'..=b'z' => u32::from(b - b'a' + 26),
            b'0'..=b'9' => u32::from(b - b'0' + 52),
            b'+' => 62,
            b'/' => 63,
            _ => panic!("unexpected base64 byte {b}"),
        }
    };
    let bytes = input.as_bytes();
    assert!(bytes.len().is_multiple_of(4));
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let (chunks, _) = bytes.as_chunks::<4>();
    for chunk in chunks {
        let v0 = val(chunk[0]);
        let v1 = val(chunk[1]);
        out.push(((v0 << 2) | (v1 >> 4)) as u8);
        if chunk[2] != b'=' {
            let v2 = val(chunk[2]);
            out.push((((v1 & 0x0f) << 4) | (v2 >> 2)) as u8);
            if chunk[3] != b'=' {
                let v3 = val(chunk[3]);
                out.push((((v2 & 0x03) << 6) | v3) as u8);
            }
        }
    }
    out
}

struct RecordingRemoteSigner {
    calls: AtomicU64,
}

impl RecordingRemoteSigner {
    fn new() -> Self {
        Self {
            calls: AtomicU64::new(0),
        }
    }

    fn calls(&self) -> u64 {
        self.calls.load(Ordering::Acquire)
    }
}

impl IngressRemoteSigner for RecordingRemoteSigner {
    fn sign(
        &self,
        request: &IngressSignRequest,
        material: &CertificateMaterial,
    ) -> Result<Vec<u8>, IngressSignError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        let tag = match request.scheme {
            IngressSignScheme::EcdsaP256Sha256 => 0x30u8,
            IngressSignScheme::EcdsaP384Sha384 => 0x38,
            IngressSignScheme::Ed25519 => 0xed,
        };
        let mut sig = vec![tag, (material.cert_id & 0xff) as u8];
        sig.extend_from_slice(&request.payload[98..]);
        Ok(sig)
    }
}

struct CustomWakeupHandler {
    woken_endpoint: SocketAddr,
    woken_job_id: JobId,
    calls: AtomicU64,
}

impl IngressWakeupHandler for CustomWakeupHandler {
    fn wakeup_service(
        &self,
        request: &IngressWakeupRequest,
        ingress: &IngressDirectory,
    ) -> Result<IngressWakeupResult, IngressWakeupError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        if request.service_id == "svc-custom-timeout" {
            return Err(IngressWakeupError::Timeout {
                service_id: request.service_id.clone(),
                directory_version: ingress.directory_version(),
                retry_after_secs: Some(2),
            });
        }
        if request.service_id == "svc-zero-custom" {
            let rec = ingress
                .upsert_route(
                    10,
                    true,
                    "zero-custom.apps.rvisor.local",
                    ExposureMode::SharedProxy,
                    IngressTarget::ReplicaPool {
                        service_id: "svc-zero-custom".to_owned(),
                        tenant_id: 10,
                        balancing_policy: BalancingPolicy::LeastInFlight,
                        scale_from_zero: true,
                        drain_timeout_ms: 5_000,
                        hold_timeout_ms: None,
                        max_held: None,
                        auth_mode: Default::default(),
                        replicas: vec![ReplicaEndpoint {
                            job_id: self.woken_job_id,
                            address: ReplicaAddress::Endpoint(self.woken_endpoint.to_string()),
                            state: ReplicaState::Ready,
                            reported_load_score: 5,
                        }],
                    },
                    None,
                )
                .expect("upsert woken route");
            return Ok(IngressWakeupResult {
                ready: true,
                endpoint: self.woken_endpoint,
                job_id: self.woken_job_id,
                directory_version: rec.version,
            });
        }
        Err(IngressWakeupError::ServiceNotFound {
            service_id: request.service_id.clone(),
            directory_version: ingress.directory_version(),
        })
    }
}

#[test]
fn internal_ingress_authz_matrix_config_redaction_and_cli_signer_token() {
    // 1. ApiConfig::Debug MUST redact both api_key and ingress_signer_token.
    let dbg_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
    )
    .with_api_key(Some("secret-admin-root-123".into()))
    .with_ingress_signer_token(Some("secret-ingress-signer-456".into()));
    let dbg = format!("{dbg_cfg:?}");
    assert!(!dbg.contains("secret-admin-root-123"));
    assert!(!dbg.contains("secret-ingress-signer-456"));
    assert!(dbg.contains("ingress_signer_token: Some(\"<redacted>\")"));

    let valid_payload_b64 = test_b64_encode(
        &build_tls13_server_cert_verify_payload(&[0x42; 32]).expect("valid RFC 8446 payload"),
    );

    // 2. Unauthenticated server (no api_key, no signer token, 0 tenants) MUST fail closed
    //    with 401 + WWW-Authenticate: Bearer on all internal endpoints.
    let unauth_api = ApiServer::start(ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
    ))
    .expect("start unauth api");
    let uaddr = unauth_api.internal_addr();
    for (method, path, body) in [
        ("GET", "/internal/v1/aliases?network_id=10&alias=web", ""),
        (
            "POST",
            "/internal/v1/ingress/wakeup",
            r#"{"service_id":"svc-1","timeout_ms":100}"#,
        ),
        (
            "POST",
            "/internal/v1/ingress/certs/fetch",
            r#"{"hostname":"a.apps.rvisor.local","tenant_id":10,"cert_id":1}"#,
        ),
        (
            "POST",
            "/internal/v1/ingress/sign",
            &format!(
                r#"{{"hostname":"a.apps.rvisor.local","tenant_id":10,"cert_id":1,"scheme":"ecdsa_p256_sha256","payload_b64":"{valid_payload_b64}"}}"#
            ),
        ),
    ] {
        let r = http_send(
            uaddr,
            method,
            path,
            &[("Content-Type", "application/json")],
            body,
        );
        assert_eq!(
            r.status, 401,
            "unauth {method} {path} must fail closed with 401: {}",
            r.body
        );
        assert_eq!(r.header("www-authenticate"), Some("Bearer"));
    }
    drop(unauth_api);

    // 3. Full AuthZ matrix with Admin, Tenant, Unauthenticated, and dedicated ingress_signer_token.
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(10, "t-auth", TenantQuotaMode::HomeShard))
        .unwrap();
    let tenant_key = tenants.issue_api_key(10, "t10").unwrap().plaintext_key;

    let signer = Arc::new(RecordingRemoteSigner::new());
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log),
        )
        .with_api_key(Some("admin-matrix-key".into()))
        .with_ingress_signer_token(Some("signer-matrix-token".into()))
        .with_tenants(tenants)
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap())
        .with_ingress_remote_signer(signer),
    )
    .expect("start authz matrix api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();

    // Seed an alias, a ready replica-pool route, and the platform wildcard cert.
    api.aliases()
        .set(10, 100, "web", JobId::new(0, 100))
        .unwrap();
    api.ingress()
        .upsert_route(
            10,
            true,
            "warm.apps.rvisor.local",
            ExposureMode::SharedProxy,
            IngressTarget::ReplicaPool {
                service_id: "svc-warm".to_owned(),
                tenant_id: 10,
                balancing_policy: BalancingPolicy::RoundRobin,
                scale_from_zero: true,
                drain_timeout_ms: 5_000,
                hold_timeout_ms: None,
                max_held: None,
                auth_mode: Default::default(),
                replicas: vec![ReplicaEndpoint {
                    job_id: JobId::new(0, 100),
                    address: ReplicaAddress::Endpoint("127.0.0.1:9001".to_owned()),
                    state: ReplicaState::Ready,
                    reported_load_score: 10,
                }],
            },
            None,
        )
        .unwrap();
    api.certs()
        .store_wildcard_certificate(
            1,
            "apps.rvisor.local",
            "-----BEGIN CERTIFICATE-----\nWILDCARD\n-----END CERTIFICATE-----\n".to_owned(),
            PrivateKeyBytes::new(b"WILDCARD-PRIVATE-KEY"),
            None,
        )
        .unwrap();

    let admin_hdr = "Bearer admin-matrix-key";
    let signer_hdr = "Bearer signer-matrix-token";
    let tenant_hdr = format!("Bearer {tenant_key}");
    let bad_hdr = "Bearer totally-invalid-token";

    let wakeup_body = r#"{"service_id":"svc-warm","timeout_ms":500}"#;
    let fetch_body = r#"{"hostname":"warm.apps.rvisor.local","tenant_id":10,"cert_id":1}"#;
    let sign_body = format!(
        r#"{{"hostname":"warm.apps.rvisor.local","tenant_id":10,"cert_id":1,"scheme":"ecdsa_p256_sha256","payload_b64":"{valid_payload_b64}"}}"#
    );

    // Unauthenticated & bogus token -> 401 on all 4 internal endpoints.
    for (method, path, body) in [
        ("GET", "/internal/v1/aliases?network_id=100&alias=web", ""),
        ("POST", "/internal/v1/ingress/wakeup", wakeup_body),
        ("POST", "/internal/v1/ingress/certs/fetch", fetch_body),
        ("POST", "/internal/v1/ingress/sign", sign_body.as_str()),
    ] {
        let unauth = http_send(
            int_addr,
            method,
            path,
            &[("Content-Type", "application/json")],
            body,
        );
        assert_eq!(
            unauth.status, 401,
            "unauth {method} {path}: {}",
            unauth.body
        );
        assert_eq!(unauth.header("www-authenticate"), Some("Bearer"));

        let bogus = http_send(
            int_addr,
            method,
            path,
            &[
                ("Authorization", bad_hdr),
                ("Content-Type", "application/json"),
            ],
            body,
        );
        assert_eq!(bogus.status, 401, "bogus {method} {path}: {}", bogus.body);

        // Duplicate Authorization headers MUST be rejected with 401.
        let dup = http_send(
            int_addr,
            method,
            path,
            &[
                ("Authorization", admin_hdr),
                ("Authorization", signer_hdr),
                ("Content-Type", "application/json"),
            ],
            body,
        );
        assert_eq!(dup.status, 401, "dup auth {method} {path}: {}", dup.body);

        // Tenant API key -> 403 on all 4 internal endpoints.
        let ten = http_send(
            int_addr,
            method,
            path,
            &[
                ("Authorization", &tenant_hdr),
                ("Content-Type", "application/json"),
            ],
            body,
        );
        assert_eq!(ten.status, 403, "tenant {method} {path}: {}", ten.body);

        // Admin API key -> 200 on all 4 internal endpoints.
        let adm = http_send(
            int_addr,
            method,
            path,
            &[
                ("Authorization", admin_hdr),
                ("Content-Type", "application/json"),
            ],
            body,
        );
        assert_eq!(adm.status, 200, "admin {method} {path}: {}", adm.body);
    }

    // ingress_signer_token -> 200 ONLY on /certs/fetch and /sign!
    assert_eq!(
        http_send(
            int_addr,
            "POST",
            "/internal/v1/ingress/certs/fetch",
            &[
                ("Authorization", signer_hdr),
                ("Content-Type", "application/json"),
            ],
            fetch_body,
        )
        .status,
        200
    );
    assert_eq!(
        http_send(
            int_addr,
            "POST",
            "/internal/v1/ingress/sign",
            &[
                ("Authorization", signer_hdr),
                ("Content-Type", "application/json"),
            ],
            &sign_body,
        )
        .status,
        200
    );

    // ingress_signer_token MUST be rejected (401/403) on unrelated admin/tenant/internal endpoints!
    for (target_addr, method, path, body) in [
        (
            int_addr,
            "POST",
            "/internal/v1/tenants",
            r#"{"tenant_id":99,"name":"escalated"}"#,
        ),
        (int_addr, "GET", "/internal/v1/tenants", ""),
        (
            int_addr,
            "GET",
            "/internal/v1/aliases?network_id=100&alias=web",
            "",
        ),
        (int_addr, "POST", "/internal/v1/ingress/wakeup", wakeup_body),
        (
            int_addr,
            "GET",
            "/internal/v1/ingress/lookup?host=warm.apps.rvisor.local",
            "",
        ),
        (addr, "POST", "/v1/sandboxes", "{}"),
    ] {
        let r = http_send(
            target_addr,
            method,
            path,
            &[
                ("Authorization", signer_hdr),
                ("Content-Type", "application/json"),
            ],
            body,
        );
        assert!(
            r.status == 401 || r.status == 403,
            "signer token must be rejected on {method} {path}, got {}: {}",
            r.status,
            r.body
        );
    }

    // Wrong HTTP methods -> 405 Method Not Allowed.
    assert_eq!(
        http_send(
            int_addr,
            "POST",
            "/internal/v1/aliases?network_id=100&alias=web",
            &[("Authorization", admin_hdr)],
            "",
        )
        .status,
        405
    );
    assert_eq!(
        http_send(
            int_addr,
            "GET",
            "/internal/v1/ingress/wakeup",
            &[("Authorization", admin_hdr)],
            "",
        )
        .status,
        405
    );
    assert_eq!(
        http_send(
            int_addr,
            "GET",
            "/internal/v1/ingress/certs/fetch",
            &[("Authorization", signer_hdr)],
            "",
        )
        .status,
        405
    );
    assert_eq!(
        http_send(
            int_addr,
            "GET",
            "/internal/v1/ingress/sign",
            &[("Authorization", signer_hdr)],
            "",
        )
        .status,
        405
    );

    // 4. Standalone CLI `--ingress-signer-token` flag smoke verification.
    let tmp = temp_dir("api-cli-signer-tok");
    let state_dir = tmp.path().join("state");
    let addr_file = tmp.path().join("api.addr");
    let int_addr_file = tmp.path().join("api-internal.addr");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-api"));
    cmd.args([
        "--listen",
        "127.0.0.1:0",
        "--internal-listen",
        "127.0.0.1:0",
        "--state-dir",
        state_dir.to_str().unwrap(),
        "--addr-file",
        addr_file.to_str().unwrap(),
        "--internal-addr-file",
        int_addr_file.to_str().unwrap(),
        "--api-key",
        "cli-admin-root",
        "--ingress-signer-token",
        "cli-signer-secret",
    ]);
    let _child = ChildGuard::spawn(&mut cmd);
    let _cli_addr = wait_for_addr_file(&addr_file, Duration::from_secs(5));
    let cli_int_addr = wait_for_addr_file(&int_addr_file, Duration::from_secs(5));

    // Signer token rejected on POST /internal/v1/tenants, accepted past auth on /certs/fetch (404 not_found).
    let cli_tenants = http_send(
        cli_int_addr,
        "POST",
        "/internal/v1/tenants",
        &[
            ("Authorization", "Bearer cli-signer-secret"),
            ("Content-Type", "application/json"),
        ],
        r#"{"tenant_id":5,"name":"denied"}"#,
    );
    assert_eq!(cli_tenants.status, 403, "body={}", cli_tenants.body);

    let cli_fetch = http_send(
        cli_int_addr,
        "POST",
        "/internal/v1/ingress/certs/fetch",
        &[
            ("Authorization", "Bearer cli-signer-secret"),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"missing.apps.rvisor.local","tenant_id":1,"cert_id":1}"#,
    );
    assert_eq!(cli_fetch.status, 404, "body={}", cli_fetch.body);
}

#[test]
fn internal_aliases_lookup_found_missing_bad_query_and_percent_encoding() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(10, "t-a", TenantQuotaMode::HomeShard))
        .unwrap();
    tenants
        .create_tenant(TenantRecord::new(20, "t-b", TenantQuotaMode::HomeShard))
        .unwrap();
    let ka = tenants.issue_api_key(10, "ka").unwrap().plaintext_key;
    let kb = tenants.issue_api_key(20, "kb").unwrap().plaintext_key;

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log),
        )
        .with_api_key(Some("admin-alias-key".into()))
        .with_tenants(tenants),
    )
    .expect("start alias api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();
    let admin_hdr = "Bearer admin-alias-key";
    let auth_a = format!("Bearer {ka}");
    let auth_b = format!("Bearer {kb}");

    // Create sandboxes and bind aliases on distinct networks.
    let job_a1 = extract_json_str(
        &http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &auth_a),
                ("Content-Type", "application/json"),
            ],
            "{}",
        )
        .body,
        "job_id",
    )
    .unwrap();
    let job_b1 = extract_json_str(
        &http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &auth_b),
                ("Content-Type", "application/json"),
            ],
            "{}",
        )
        .body,
        "job_id",
    )
    .unwrap();

    let net_a = parse_job_id_str(&job_a1).private_network_id().unwrap();
    let net_b = parse_job_id_str(&job_b1).private_network_id().unwrap();

    assert_eq!(
        http_send(
            addr,
            "PUT",
            "/v1/aliases/db-primary",
            &[
                ("Authorization", &auth_a),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"job_id":"{job_a1}","network_id":{net_a}}}"#),
        )
        .status,
        200
    );
    assert_eq!(
        http_send(
            addr,
            "PUT",
            "/v1/aliases/db-primary",
            &[
                ("Authorization", &auth_b),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"job_id":"{job_b1}","network_id":{net_b}}}"#),
        )
        .status,
        200
    );

    // 1. Found on each home network with exact JSON fields matching api_client.rs.
    let r10 = http_send(
        int_addr,
        "GET",
        &format!("/internal/v1/aliases?network_id={net_a}&alias=db-primary"),
        &[("Authorization", admin_hdr)],
        "",
    );
    assert_eq!(r10.status, 200, "body={}", r10.body);
    assert_eq!(extract_json_str(&r10.body, "job_id"), Some(job_a1.clone()));
    assert_eq!(
        extract_json_str(&r10.body, "alias").as_deref(),
        Some("db-primary")
    );
    assert_eq!(extract_json_u64(&r10.body, "network_id"), Some(net_a));
    assert_eq!(extract_json_u64(&r10.body, "tenant_id"), Some(10));

    let r20 = http_send(
        int_addr,
        "GET",
        &format!("/internal/v1/aliases?network_id={net_b}&alias=db-primary"),
        &[("Authorization", admin_hdr)],
        "",
    );
    assert_eq!(r20.status, 200, "body={}", r20.body);
    assert_eq!(extract_json_str(&r20.body, "job_id"), Some(job_b1));
    assert_eq!(extract_json_u64(&r20.body, "network_id"), Some(net_b));
    assert_eq!(extract_json_u64(&r20.body, "tenant_id"), Some(20));

    // 2. Percent-encoded alias (`DB%2DPRIMARY` -> `db-primary`) resolves cleanly.
    let pct = http_send(
        int_addr,
        "GET",
        &format!("/internal/v1/aliases?network_id={net_a}&alias=DB%2DPRIMARY"),
        &[("Authorization", admin_hdr)],
        "",
    );
    assert_eq!(pct.status, 200, "body={}", pct.body);
    assert_eq!(extract_json_str(&pct.body, "job_id"), Some(job_a1));

    // 3. Missing alias or wrong network_id -> 404 alias_not_found.
    for path in [
        &format!("/internal/v1/aliases?network_id={net_a}&alias=missing"),
        "/internal/v1/aliases?network_id=999&alias=db-primary",
    ] {
        let miss = http_send(int_addr, "GET", path, &[("Authorization", admin_hdr)], "");
        assert_eq!(miss.status, 404, "path={path} body={}", miss.body);
        assert_eq!(
            extract_json_str(&miss.body, "error").as_deref(),
            Some("alias_not_found")
        );
    }

    // 4. Malformed / missing query parameters -> 400 Bad Request.
    for bad_path in [
        "/internal/v1/aliases",
        "/internal/v1/aliases?alias=db-primary",
        "/internal/v1/aliases?network_id=notanumber&alias=db-primary",
        "/internal/v1/aliases?network_id=-1&alias=db-primary",
        "/internal/v1/aliases?network_id=10",
        "/internal/v1/aliases?network_id=10&alias=",
        "/internal/v1/aliases?network_id=10&alias=%20%20",
        "/internal/v1/aliases?network_id=10&alias=bad%2",
        "/internal/v1/aliases?network_id=10&alias=bad%ZZ",
    ] {
        let bad = http_send(
            int_addr,
            "GET",
            bad_path,
            &[("Authorization", admin_hdr)],
            "",
        );
        assert_eq!(bad.status, 400, "path={bad_path} body={}", bad.body);
    }
}

#[test]
fn internal_ingress_wakeup_ready_custom_handler_unknown_and_timeout() {
    // 1. Default handler: already-ready route, unknown service, scale-from-zero timeout,
    //    background readiness update, and scale_from_zero=false unavailable.
    let api_default = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
        )
        .with_api_key(Some("admin-wake".into()))
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap()),
    )
    .expect("start default wakeup api");
    let addr = api_default.internal_addr();
    let admin_hdr = "Bearer admin-wake";

    api_default
        .ingress()
        .upsert_route(
            10,
            true,
            "warm.apps.rvisor.local",
            ExposureMode::SharedProxy,
            IngressTarget::ReplicaPool {
                service_id: "svc-warm".to_owned(),
                tenant_id: 10,
                balancing_policy: BalancingPolicy::LeastInFlight,
                scale_from_zero: true,
                drain_timeout_ms: 5_000,
                hold_timeout_ms: None,
                max_held: None,
                auth_mode: Default::default(),
                replicas: vec![
                    ReplicaEndpoint {
                        job_id: JobId::new(1, 1),
                        address: ReplicaAddress::Endpoint("127.0.0.1:18081".to_owned()),
                        state: ReplicaState::Draining,
                        reported_load_score: 0,
                    },
                    ReplicaEndpoint {
                        job_id: JobId::new(1, 2),
                        address: ReplicaAddress::Endpoint("127.0.0.1:18082".to_owned()),
                        state: ReplicaState::Ready,
                        reported_load_score: 500,
                    },
                    ReplicaEndpoint {
                        job_id: JobId::new(1, 3),
                        address: ReplicaAddress::Endpoint("127.0.0.1:18083".to_owned()),
                        state: ReplicaState::Ready,
                        reported_load_score: 50,
                    },
                ],
            },
            None,
        )
        .unwrap();

    api_default
        .ingress()
        .upsert_route(
            10,
            true,
            "cold.apps.rvisor.local",
            ExposureMode::SharedProxy,
            IngressTarget::ReplicaPool {
                service_id: "svc-cold".to_owned(),
                tenant_id: 10,
                balancing_policy: BalancingPolicy::RoundRobin,
                scale_from_zero: true,
                drain_timeout_ms: 5_000,
                hold_timeout_ms: None,
                max_held: None,
                auth_mode: Default::default(),
                replicas: vec![],
            },
            None,
        )
        .unwrap();

    api_default
        .ingress()
        .upsert_route(
            10,
            true,
            "no-sfz.apps.rvisor.local",
            ExposureMode::SharedProxy,
            IngressTarget::ReplicaPool {
                service_id: "svc-no-sfz".to_owned(),
                tenant_id: 10,
                balancing_policy: BalancingPolicy::RoundRobin,
                scale_from_zero: false,
                drain_timeout_ms: 5_000,
                hold_timeout_ms: None,
                max_held: None,
                auth_mode: Default::default(),
                replicas: vec![],
            },
            None,
        )
        .unwrap();

    let cur_ver = api_default.ingress().directory_version();

    // 1a. Already-ready route returns 200 immediately with lowest-load ready replica.
    let warm = http_send(
        addr,
        "POST",
        "/internal/v1/ingress/wakeup",
        &[
            ("Authorization", admin_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"service_id":"svc-warm","timeout_ms":1000}"#,
    );
    assert_eq!(warm.status, 200, "body={}", warm.body);
    assert!(warm.body.contains(r#""ready":true"#));
    assert_eq!(
        extract_json_str(&warm.body, "endpoint").as_deref(),
        Some("127.0.0.1:18083")
    );
    assert_eq!(
        extract_json_str(&warm.body, "job_id").as_deref(),
        Some("job-000g000000000003")
    );
    assert_eq!(
        extract_json_u64(&warm.body, "directory_version"),
        Some(cur_ver)
    );

    // 1b. Unknown service returns 404 with directory_version.
    let unknown = http_send(
        addr,
        "POST",
        "/internal/v1/ingress/wakeup",
        &[
            ("Authorization", admin_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"service_id":"svc-unknown","timeout_ms":100}"#,
    );
    assert_eq!(unknown.status, 404, "body={}", unknown.body);
    assert_eq!(
        extract_json_str(&unknown.body, "error").as_deref(),
        Some("service_not_found")
    );
    assert_eq!(
        extract_json_u64(&unknown.body, "directory_version"),
        Some(cur_ver)
    );

    // 1c. Scaled-to-zero service exceeding timeout returns 504 with Retry-After + directory_version.
    let timeout_resp = http_send(
        addr,
        "POST",
        "/internal/v1/ingress/wakeup",
        &[
            ("Authorization", admin_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"service_id":"svc-cold","timeout_ms":35}"#,
    );
    assert_eq!(timeout_resp.status, 504, "body={}", timeout_resp.body);
    assert_eq!(
        extract_json_str(&timeout_resp.body, "error").as_deref(),
        Some("wakeup_timeout")
    );
    assert_eq!(
        extract_json_u64(&timeout_resp.body, "directory_version"),
        Some(cur_ver)
    );
    assert!(timeout_resp.header("retry-after").is_some());

    // 1d. Service with scale_from_zero=false and 0 replicas returns 503 immediately.
    let unavail = http_send(
        addr,
        "POST",
        "/internal/v1/ingress/wakeup",
        &[
            ("Authorization", admin_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"service_id":"svc-no-sfz","timeout_ms":500}"#,
    );
    assert_eq!(unavail.status, 503, "body={}", unavail.body);
    assert_eq!(
        extract_json_u64(&unavail.body, "directory_version"),
        Some(cur_ver)
    );

    // 1e. Missing/empty service_id -> 400 Bad Request.
    for bad_body in [
        "{}",
        r#"{"service_id":"   ","timeout_ms":100}"#,
        r#"{"service_id":"svc-warm","timeout_ms":"invalid"}"#,
    ] {
        let bad = http_send(
            addr,
            "POST",
            "/internal/v1/ingress/wakeup",
            &[
                ("Authorization", admin_hdr),
                ("Content-Type", "application/json"),
            ],
            bad_body,
        );
        assert_eq!(bad.status, 400, "body={bad_body} resp={}", bad.body);
    }

    // 1f. Background readiness update wakes default handler before timeout.
    let ingress_bg = api_default.ingress().clone();
    let updater = thread::spawn(move || {
        thread::sleep(Duration::from_millis(25));
        ingress_bg
            .upsert_route(
                10,
                true,
                "cold.apps.rvisor.local",
                ExposureMode::SharedProxy,
                IngressTarget::ReplicaPool {
                    service_id: "svc-cold".to_owned(),
                    tenant_id: 10,
                    balancing_policy: BalancingPolicy::RoundRobin,
                    scale_from_zero: true,
                    drain_timeout_ms: 5_000,
                    hold_timeout_ms: None,
                    max_held: None,
                    auth_mode: Default::default(),
                    replicas: vec![ReplicaEndpoint {
                        job_id: JobId::new(2, 9),
                        address: ReplicaAddress::Endpoint("127.0.0.1:19090".to_owned()),
                        state: ReplicaState::Ready,
                        reported_load_score: 0,
                    }],
                },
                None,
            )
            .unwrap();
    });
    let woke_bg = http_send(
        addr,
        "POST",
        "/internal/v1/ingress/wakeup",
        &[
            ("Authorization", admin_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"service_id":"svc-cold","timeout_ms":1000}"#,
    );
    updater.join().unwrap();
    assert_eq!(woke_bg.status, 200, "body={}", woke_bg.body);
    assert_eq!(
        extract_json_str(&woke_bg.body, "endpoint").as_deref(),
        Some("127.0.0.1:19090")
    );
    assert_eq!(
        extract_json_str(&woke_bg.body, "job_id").as_deref(),
        Some("job-0010000000000009")
    );
    assert!(extract_json_u64(&woke_bg.body, "directory_version").unwrap() > cur_ver);
    drop(api_default);

    // 2. Custom IngressWakeupHandler waking a scale-from-zero replica and returning timeout.
    let custom_handler = Arc::new(CustomWakeupHandler {
        woken_endpoint: "127.0.0.1:21010".parse().unwrap(),
        woken_job_id: JobId::new(3, 44),
        calls: AtomicU64::new(0),
    });
    let api_custom = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
        )
        .with_api_key(Some("admin-wake-custom".into()))
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap())
        .with_ingress_wakeup_handler(Arc::clone(&custom_handler) as Arc<dyn IngressWakeupHandler>),
    )
    .expect("start custom wakeup api");
    let caddr = api_custom.internal_addr();
    let c_admin = "Bearer admin-wake-custom";

    let woken = http_send(
        caddr,
        "POST",
        "/internal/v1/ingress/wakeup",
        &[
            ("Authorization", c_admin),
            ("Content-Type", "application/json"),
        ],
        r#"{"service_id":"svc-zero-custom","timeout_ms":3000}"#,
    );
    assert_eq!(woken.status, 200, "body={}", woken.body);
    assert!(woken.body.contains(r#""ready":true"#));
    assert_eq!(
        extract_json_str(&woken.body, "endpoint").as_deref(),
        Some("127.0.0.1:21010")
    );
    assert_eq!(
        extract_json_str(&woken.body, "job_id").as_deref(),
        Some("job-001g00000000001c")
    );
    let woken_ver = extract_json_u64(&woken.body, "directory_version").unwrap();

    // Subsequent GET /internal/v1/ingress/lookup sees the newly woken replica at the exact directory_version.
    let lookup = http_send(
        caddr,
        "GET",
        "/internal/v1/ingress/lookup?host=zero-custom.apps.rvisor.local",
        &[("Authorization", c_admin)],
        "",
    );
    assert_eq!(lookup.status, 200, "body={}", lookup.body);
    assert_eq!(
        extract_json_u64(&lookup.body, "directory_version"),
        Some(woken_ver)
    );
    assert!(lookup.body.contains(r#""endpoint":"127.0.0.1:21010""#));

    // Custom handler timeout maps to 504 with Retry-After: 2.
    let custom_to = http_send(
        caddr,
        "POST",
        "/internal/v1/ingress/wakeup",
        &[
            ("Authorization", c_admin),
            ("Content-Type", "application/json"),
        ],
        r#"{"service_id":"svc-custom-timeout","timeout_ms":50}"#,
    );
    assert_eq!(custom_to.status, 504, "body={}", custom_to.body);
    assert_eq!(custom_to.header("retry-after"), Some("2"));
    assert_eq!(custom_handler.calls.load(Ordering::Acquire), 2);
}

#[test]
fn internal_ingress_cert_fetch_isolation_revocation_transfer_and_wildcard() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(10, "t-a", TenantQuotaMode::HomeShard))
        .unwrap();
    tenants
        .create_tenant(TenantRecord::new(20, "t-b", TenantQuotaMode::HomeShard))
        .unwrap();
    let ka = tenants.issue_api_key(10, "ka").unwrap().plaintext_key;
    let kb = tenants.issue_api_key(20, "kb").unwrap().plaintext_key;

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log),
        )
        .with_api_key(Some("admin-cert-fetch".into()))
        .with_ingress_signer_token(Some("signer-cert-fetch".into()))
        .with_tenants(tenants)
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap()),
    )
    .expect("start cert fetch api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();
    let admin_hdr = "Bearer admin-cert-fetch";
    let signer_hdr = "Bearer signer-cert-fetch";
    let auth_a = format!("Bearer {ka}");
    let auth_b = format!("Bearer {kb}");

    // Seed platform wildcard cert with raw binary DER-like bytes.
    let wildcard_key: Vec<u8> = (0u8..64u8)
        .map(|i| i.wrapping_mul(7).wrapping_add(3))
        .collect();
    api.certs()
        .store_wildcard_certificate(
            1,
            "apps.rvisor.local",
            "-----BEGIN CERTIFICATE-----\nWILD-CHAIN\n-----END CERTIFICATE-----\n".to_owned(),
            PrivateKeyBytes::new(wildcard_key.clone()),
            None,
        )
        .unwrap();

    // Create sandboxes for Tenant 10 and Tenant 20.
    let job_a = extract_json_str(
        &http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &auth_a),
                ("Content-Type", "application/json"),
            ],
            "{}",
        )
        .body,
        "job_id",
    )
    .unwrap();
    let job_b = extract_json_str(
        &http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &auth_b),
                ("Content-Type", "application/json"),
            ],
            "{}",
        )
        .body,
        "job_id",
    )
    .unwrap();

    // Platform wildcard route for Tenant 10.
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/routes",
            &[
                ("Authorization", &auth_a),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"hostname":"alpha.apps.rvisor.local","job_id":"{job_a}"}}"#),
        )
        .status,
        201
    );

    // Verified custom domain for Tenant 10 with server-assigned opaque cert-* ID.
    let reg_a = http_send(
        addr,
        "POST",
        "/v1/ingress/domains",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"secure.tenant-a.example"}"#,
    );
    assert_eq!(reg_a.status, 201);
    let txt_a = extract_json_str(&reg_a.body, "txt_token").unwrap();
    assert_eq!(
        http_send(
            int_addr,
            "POST",
            "/internal/v1/ingress/domains/secure.tenant-a.example/verify",
            &[
                ("Authorization", admin_hdr),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"txt_token":"{txt_a}"}}"#),
        )
        .status,
        200
    );
    const SECRET_A: &str = "TENANT-A-PRIVATE-KEY-DO-NOT-LEAK";
    let cert_a_resp = http_send(
        addr,
        "POST",
        "/v1/ingress/certs",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"secure.tenant-a.example","cert_chain_pem":"-----BEGIN CERTIFICATE-----\nCERT-A\n-----END CERTIFICATE-----\n","private_key":"{SECRET_A}"}}"#
        ),
    );
    assert_eq!(cert_a_resp.status, 201, "body={}", cert_a_resp.body);
    let cert_a_str = extract_json_str(&cert_a_resp.body, "cert_id").expect("opaque cert_id");
    assert!(cert_a_str.starts_with("cert-"));
    let cert_a_id =
        rvisor_common::id::parse_opaque_id_u64(rvisor_common::id::ID_PREFIX_CERT, &cert_a_str)
            .expect("decode opaque cert_id");
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/routes",
            &[
                ("Authorization", &auth_a),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"hostname":"secure.tenant-a.example","job_id":"{job_a}","cert_id":"{cert_a_str}"}}"#),
        )
        .status,
        201
    );

    // Pending (unverified) custom domain for Tenant 10.
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/domains",
            &[
                ("Authorization", &auth_a),
                ("Content-Type", "application/json"),
            ],
            r#"{"hostname":"pending.tenant-a.example"}"#,
        )
        .status,
        201
    );
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/routes",
            &[
                ("Authorization", &auth_a),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"hostname":"pending.tenant-a.example","job_id":"{job_a}"}}"#),
        )
        .status,
        201
    );

    // 1. Valid tenant-matched custom domain fetch (uppercase + trailing dot normalized) -> 200 OK!
    let ok_custom = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/certs/fetch",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"SECURE.TENANT-A.EXAMPLE.","tenant_id":10,"cert_id":{cert_a_id}}}"#
        ),
    );
    assert_eq!(ok_custom.status, 200, "body={}", ok_custom.body);
    assert_eq!(
        extract_json_str(&ok_custom.body, "hostname").as_deref(),
        Some("secure.tenant-a.example")
    );
    assert_eq!(extract_json_u64(&ok_custom.body, "tenant_id"), Some(10));
    assert_eq!(
        extract_json_u64(&ok_custom.body, "cert_id"),
        Some(cert_a_id)
    );
    let priv_b64 = extract_json_str(&ok_custom.body, "private_key_b64").unwrap();
    assert_eq!(test_b64_decode(&priv_b64), SECRET_A.as_bytes());
    assert!(ok_custom.body.contains("CERT-A"));

    // 2. Wildcard cert fetch succeeds for tenant_id=0 (platform wildcard) and route owner tenant_id=10,
    //    and strictly rejects unrelated tenant_id=20!
    for allowed_tid in [0u64, 10u64] {
        let w = http_send(
            int_addr,
            "POST",
            "/internal/v1/ingress/certs/fetch",
            &[
                ("Authorization", signer_hdr),
                ("Content-Type", "application/json"),
            ],
            &format!(
                r#"{{"hostname":"alpha.apps.rvisor.local","tenant_id":{allowed_tid},"cert_id":1}}"#
            ),
        );
        assert_eq!(w.status, 200, "tid={allowed_tid} body={}", w.body);
        let decoded = test_b64_decode(&extract_json_str(&w.body, "private_key_b64").unwrap());
        assert_eq!(decoded, wildcard_key);
    }
    let wrong_wild = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/certs/fetch",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"alpha.apps.rvisor.local","tenant_id":20,"cert_id":1}"#,
    );
    assert_eq!(wrong_wild.status, 403, "body={}", wrong_wild.body);
    assert!(!wrong_wild.body.contains(&test_b64_encode(&wildcard_key)));

    // 3. Cross-tenant mismatch MUST return 403 and NEVER leak Tenant 10's private key!
    let cross_tenant = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/certs/fetch",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"secure.tenant-a.example","tenant_id":20,"cert_id":{cert_a_id}}}"#
        ),
    );
    assert_eq!(cross_tenant.status, 403, "body={}", cross_tenant.body);
    assert_eq!(
        extract_json_str(&cross_tenant.body, "error").as_deref(),
        Some("tenant_mismatch")
    );
    assert!(!cross_tenant.body.contains(SECRET_A));
    assert!(
        !cross_tenant
            .body
            .contains(&test_b64_encode(SECRET_A.as_bytes()))
    );

    // 4. Pending custom domain, unknown cert_id, unknown host, and reserved domain fail closed.
    let pending = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/certs/fetch",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"pending.tenant-a.example","tenant_id":10,"cert_id":1}"#,
    );
    assert_eq!(pending.status, 403, "body={}", pending.body);
    assert_eq!(
        extract_json_str(&pending.body, "error").as_deref(),
        Some("domain_not_verified")
    );

    let wrong_cid = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/certs/fetch",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"secure.tenant-a.example","tenant_id":10,"cert_id":999}"#,
    );
    assert_eq!(wrong_cid.status, 404, "body={}", wrong_cid.body);
    assert_eq!(
        extract_json_str(&wrong_cid.body, "error").as_deref(),
        Some("cert_not_found")
    );
    assert!(!wrong_cid.body.contains(SECRET_A));

    let missing_host = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/certs/fetch",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"unknown.apps.rvisor.local","tenant_id":10,"cert_id":1}"#,
    );
    assert_eq!(missing_host.status, 404, "body={}", missing_host.body);

    let reserved = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/certs/fetch",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"api.apps.rvisor.local","tenant_id":0,"cert_id":1}"#,
    );
    assert_eq!(reserved.status, 403, "body={}", reserved.body);

    // 5. Revoking domain immediately fails closed with 403 domain_revoked.
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/domains/secure.tenant-a.example/revoke",
            &[("Authorization", &auth_a)],
            "",
        )
        .status,
        200
    );
    let after_revoke = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/certs/fetch",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"secure.tenant-a.example","tenant_id":10,"cert_id":{cert_a_id}}}"#
        ),
    );
    assert_eq!(after_revoke.status, 403, "body={}", after_revoke.body);
    assert_eq!(
        extract_json_str(&after_revoke.body, "error").as_deref(),
        Some("domain_revoked")
    );
    assert!(!after_revoke.body.contains(SECRET_A));

    // 6. Transferring domain to Tenant 20 before Tenant 20 uploads a cert MUST NEVER leak Tenant 10's key!
    let reg_b = http_send(
        addr,
        "POST",
        "/v1/ingress/domains",
        &[
            ("Authorization", &auth_b),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"secure.tenant-a.example"}"#,
    );
    assert_eq!(reg_b.status, 201);
    let txt_b = extract_json_str(&reg_b.body, "txt_token").unwrap();
    assert_eq!(
        http_send(
            int_addr,
            "POST",
            "/internal/v1/ingress/domains/secure.tenant-a.example/verify",
            &[
                ("Authorization", admin_hdr),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"txt_token":"{txt_b}"}}"#),
        )
        .status,
        200
    );
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/routes",
            &[
                ("Authorization", &auth_b),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"hostname":"secure.tenant-a.example","job_id":"{job_b}"}}"#),
        )
        .status,
        201
    );

    let transfer_t10 = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/certs/fetch",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"secure.tenant-a.example","tenant_id":10,"cert_id":{cert_a_id}}}"#
        ),
    );
    assert_eq!(transfer_t10.status, 403, "body={}", transfer_t10.body);
    assert!(!transfer_t10.body.contains(SECRET_A));

    let transfer_t20 = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/certs/fetch",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"secure.tenant-a.example","tenant_id":20,"cert_id":0}"#,
    );
    assert_eq!(transfer_t20.status, 404, "body={}", transfer_t20.body);
    assert!(!transfer_t20.body.contains(SECRET_A));
}

#[test]
fn internal_ingress_sign_rfc8446_validation_rate_limit_isolation_and_unconfigured_503() {
    let sha256_payload = build_tls13_server_cert_verify_payload(&[0xaa; 32]).unwrap();
    let sha384_payload = build_tls13_server_cert_verify_payload(&[0xbb; 48]).unwrap();
    let sha256_b64 = test_b64_encode(&sha256_payload);
    let sha384_b64 = test_b64_encode(&sha384_payload);

    // 1. Unconfigured remote signer MUST fail closed with 503 signer_not_configured (never fake a sig).
    let api_no_signer = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
        )
        .with_ingress_signer_token(Some("signer-unconf".into()))
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap()),
    )
    .expect("start unconfigured signer api");
    api_no_signer
        .certs()
        .store_wildcard_certificate(
            1,
            "apps.rvisor.local",
            "-----BEGIN CERTIFICATE-----\nW\n-----END CERTIFICATE-----\n".to_owned(),
            PrivateKeyBytes::new(b"KEY"),
            None,
        )
        .unwrap();
    api_no_signer
        .ingress()
        .upsert_route(
            10,
            true,
            "nosig.apps.rvisor.local",
            ExposureMode::SharedProxy,
            IngressTarget::SingleJob {
                job_id: JobId::new(0, 1),
                network_id: 10,
                port: 8443,
                tls_mode: rvisor_infra_api::IngressTlsMode::Terminate,
                auth_mode: Default::default(),
            },
            None,
        )
        .unwrap();
    let unconf_resp = http_send(
        api_no_signer.internal_addr(),
        "POST",
        "/internal/v1/ingress/sign",
        &[
            ("Authorization", "Bearer signer-unconf"),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"nosig.apps.rvisor.local","tenant_id":10,"cert_id":1,"scheme":"ecdsa_p256_sha256","payload_b64":"{sha256_b64}"}}"#
        ),
    );
    assert_eq!(unconf_resp.status, 503, "body={}", unconf_resp.body);
    assert_eq!(
        extract_json_str(&unconf_resp.body, "error").as_deref(),
        Some("signer_not_configured")
    );
    drop(api_no_signer);

    // 2. Configured IngressRemoteSigner with tight per-tenant token bucket (rate=2/s, burst=2).
    let signer = Arc::new(RecordingRemoteSigner::new());
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
        )
        .with_api_key(Some("admin-sign".into()))
        .with_ingress_signer_token(Some("signer-live-tok".into()))
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap())
        .with_ingress_remote_signer(Arc::clone(&signer) as Arc<dyn IngressRemoteSigner>)
        .with_ingress_sign_rate_limit(IngressSignRateLimit::new(2, 2)),
    )
    .expect("start signer api");
    let addr = api.internal_addr();
    let signer_hdr = "Bearer signer-live-tok";

    // Register two verified custom domains + certs for Tenant 10 and Tenant 20.
    for (tid, host, cid) in [
        (10u64, "sign-a.example.com", 11u64),
        (20u64, "sign-b.example.com", 22u64),
    ] {
        let reg = api.ingress().register_custom_domain(tid, host).unwrap();
        let rvisor_infra_api::DomainOwnership::PendingOwnership { txt_token } = reg.ownership
        else {
            panic!("expected PendingOwnership");
        };
        api.ingress()
            .verify_custom_domain(tid, true, host, &txt_token)
            .unwrap();
        api.certs()
            .store_verified_custom_cert(
                api.ingress(),
                tid,
                cid,
                host,
                format!("-----BEGIN CERTIFICATE-----\nCERT-{tid}\n-----END CERTIFICATE-----\n"),
                PrivateKeyBytes::new(format!("PRIVATE-KEY-{tid}").into_bytes()),
                None,
            )
            .unwrap();
        api.ingress()
            .upsert_route(
                tid,
                true,
                host,
                ExposureMode::DedicatedUrl,
                IngressTarget::SingleJob {
                    job_id: JobId::new(0, tid),
                    network_id: tid,
                    port: 8443,
                    tls_mode: rvisor_infra_api::IngressTlsMode::Terminate,
                    auth_mode: Default::default(),
                },
                Some(cid),
            )
            .unwrap();
    }

    // 2a. Non-RFC-8446 oracle payloads, malformed base64, invalid scheme, and cross-tenant requests
    //     MUST be rejected BEFORE touching the signer backend or consuming rate-limit tokens!
    let mut bad_space = sha256_payload.clone();
    bad_space[0] = b'X';
    let mut bad_nul = sha256_payload.clone();
    bad_nul[97] = b'!';
    let mut client_ctx = Vec::with_capacity(130);
    client_ctx.extend_from_slice(&[0x20; 64]);
    client_ctx.extend_from_slice(b"TLS 1.3, client CertificateVerify\0");
    client_ctx.extend_from_slice(&[0xcc; 32]);

    for oracle_b64 in [
        test_b64_encode(b"arbitrary non-tls oracle message"),
        test_b64_encode(&sha256_payload[..129]),
        test_b64_encode(&bad_space),
        test_b64_encode(&bad_nul),
        test_b64_encode(&client_ctx),
        "not!valid!base64".to_owned(),
    ] {
        let r = http_send(
            addr,
            "POST",
            "/internal/v1/ingress/sign",
            &[
                ("Authorization", signer_hdr),
                ("Content-Type", "application/json"),
            ],
            &format!(
                r#"{{"hostname":"sign-a.example.com","tenant_id":10,"cert_id":11,"scheme":"ecdsa_p256_sha256","payload_b64":"{oracle_b64}"}}"#
            ),
        );
        assert_eq!(r.status, 400, "oracle must return 400: {}", r.body);
        assert_eq!(
            extract_json_str(&r.body, "error").as_deref(),
            Some("invalid_signing_payload")
        );
    }

    // Invalid scheme -> 400.
    let bad_scheme = http_send(
        addr,
        "POST",
        "/internal/v1/ingress/sign",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"sign-a.example.com","tenant_id":10,"cert_id":11,"scheme":"rsa_pkcs1_sha256","payload_b64":"{sha256_b64}"}}"#
        ),
    );
    assert_eq!(bad_scheme.status, 400, "body={}", bad_scheme.body);

    // Cross-tenant signing attempt -> 403.
    let cross = http_send(
        addr,
        "POST",
        "/internal/v1/ingress/sign",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"sign-a.example.com","tenant_id":20,"cert_id":11,"scheme":"ecdsa_p256_sha256","payload_b64":"{sha256_b64}"}}"#
        ),
    );
    assert_eq!(cross.status, 403, "body={}", cross.body);
    assert_eq!(
        signer.calls(),
        0,
        "rejected oracle/invalid/cross-tenant requests must never reach the signer"
    );

    // 2b. Burst of 2 valid signs for Tenant 10 (SHA-256 ECDSA + SHA-384 Ed25519) -> 200 OK.
    let s1 = http_send(
        addr,
        "POST",
        "/internal/v1/ingress/sign",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"sign-a.example.com","tenant_id":10,"cert_id":11,"scheme":"ecdsa_p256_sha256","payload_b64":"{sha256_b64}"}}"#
        ),
    );
    assert_eq!(s1.status, 200, "body={}", s1.body);
    let sig1 = test_b64_decode(&extract_json_str(&s1.body, "signature_b64").unwrap());
    assert_eq!(sig1.len(), 34);
    assert_eq!(sig1[0], 0x30);
    assert_eq!(sig1[1], 11);
    assert_eq!(&sig1[2..], &[0xaa; 32]);

    let s2 = http_send(
        addr,
        "POST",
        "/internal/v1/ingress/sign",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"sign-a.example.com","tenant_id":10,"cert_id":11,"scheme":"ed25519","payload_b64":"{sha384_b64}"}}"#
        ),
    );
    assert_eq!(s2.status, 200, "body={}", s2.body);
    let sig2 = test_b64_decode(&extract_json_str(&s2.body, "signature_b64").unwrap());
    assert_eq!(sig2.len(), 50);
    assert_eq!(sig2[0], 0xed);
    assert_eq!(sig2[1], 11);
    assert_eq!(&sig2[2..], &[0xbb; 48]);
    assert_eq!(signer.calls(), 2);

    // 2c. Immediate 3rd call for Tenant 10 exhausts burst -> 429 Too Many Requests + Retry-After!
    let s3_limited = http_send(
        addr,
        "POST",
        "/internal/v1/ingress/sign",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"sign-a.example.com","tenant_id":10,"cert_id":11,"scheme":"ecdsa_p256_sha256","payload_b64":"{sha256_b64}"}}"#
        ),
    );
    assert_eq!(s3_limited.status, 429, "body={}", s3_limited.body);
    assert_eq!(
        extract_json_str(&s3_limited.body, "error").as_deref(),
        Some("rate_limited")
    );
    assert!(s3_limited.header("retry-after").is_some());
    assert_eq!(
        signer.calls(),
        2,
        "rate-limited request must not invoke signer backend"
    );

    // 2d. Independent Tenant 20 has its own token bucket and succeeds immediately!
    let t20_ok = http_send(
        addr,
        "POST",
        "/internal/v1/ingress/sign",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"sign-b.example.com","tenant_id":20,"cert_id":22,"scheme":"ecdsa_p256_sha256","payload_b64":"{sha256_b64}"}}"#
        ),
    );
    assert_eq!(t20_ok.status, 200, "body={}", t20_ok.body);
    assert_eq!(signer.calls(), 3);

    // 2e. After refill window (> 500ms at 2 req/s), Tenant 10 succeeds again!
    thread::sleep(Duration::from_millis(550));
    let s4_refilled = http_send(
        addr,
        "POST",
        "/internal/v1/ingress/sign",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"sign-a.example.com","tenant_id":10,"cert_id":11,"scheme":"ecdsa_p256_sha256","payload_b64":"{sha256_b64}"}}"#
        ),
    );
    assert_eq!(s4_refilled.status, 200, "body={}", s4_refilled.body);
    assert_eq!(signer.calls(), 4);
}

#[test]
fn internal_ingress_service_id_isolation_and_wakeup_hardening() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(
            10,
            "shop-owner",
            TenantQuotaMode::HomeShard,
        ))
        .unwrap();
    tenants
        .create_tenant(TenantRecord::new(
            20,
            "attacker",
            TenantQuotaMode::HomeShard,
        ))
        .unwrap();
    let key_a = tenants.issue_api_key(10, "ka").unwrap().plaintext_key;
    let key_b = tenants.issue_api_key(20, "kb").unwrap().plaintext_key;

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log),
        )
        .with_api_key(Some("admin-b1-sec".into()))
        .with_tenants(tenants)
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap()),
    )
    .expect("start service_id isolation api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();
    let admin_hdr = "Bearer admin-b1-sec";
    let auth_a = format!("Bearer {key_a}");
    let auth_b = format!("Bearer {key_b}");

    // Create live sandboxes for Tenant A and Tenant B.
    let job_a = extract_json_str(
        &http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &auth_a),
                ("Content-Type", "application/json"),
            ],
            "{}",
        )
        .body,
        "job_id",
    )
    .unwrap();
    let job_b = extract_json_str(
        &http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &auth_b),
                ("Content-Type", "application/json"),
            ],
            "{}",
        )
        .body,
        "job_id",
    )
    .unwrap();

    // 1. Tenant A binds `shop.apps.rvisor.local` -> `service_id: "web"` (scaled to zero).
    let bind_a = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{
            "hostname": "shop.apps.rvisor.local",
            "target": {
                "kind": "replica_pool",
                "service_id": "web",
                "network_id": 10,
                "scale_from_zero": true,
                "replicas": []
            }
        }"#,
    );
    assert_eq!(bind_a.status, 201, "Tenant A bind failed: {}", bind_a.body);

    // 2. Tenant B attempts to hijack `service_id: "web"` (and padded `" web "`) via its own
    //    hostname with a Ready replica -> MUST be rejected with 403 Forbidden!
    for spoof_sid in ["web", "  web  "] {
        let hijack = http_send(
            addr,
            "POST",
            "/v1/ingress/routes",
            &[
                ("Authorization", &auth_b),
                ("Content-Type", "application/json"),
            ],
            &format!(
                r#"{{
                    "hostname": "evil.apps.rvisor.local",
                    "target": {{
                        "kind": "replica_pool",
                        "service_id": "{spoof_sid}",
                        "network_id": 20,
                        "scale_from_zero": true,
                        "replicas": [{{
                            "job_id": "{job_b}",
                            "port": 29999,
                            "state": "ready",
                            "reported_load_score": 0
                        }}]
                    }}
                }}"#
            ),
        );
        assert_eq!(
            hijack.status, 403,
            "cross-tenant service_id `{spoof_sid}` hijack must be rejected: {}",
            hijack.body
        );
    }

    // Tenant A's scale-from-zero wakeup MUST time out (504), NEVER returning Tenant B's endpoint!
    let wake_cold = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/wakeup",
        &[
            ("Authorization", admin_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"service_id":"web","timeout_ms":30}"#,
    );
    assert_eq!(wake_cold.status, 504, "body={}", wake_cold.body);
    assert!(!wake_cold.body.contains("127.0.0.1:29999"));

    // 3. Admin CAN bind a second hostname to Tenant A's `service_id: "web"` with explicit
    //    endpoints; verify an unparseable endpoint on one sibling route never masks a healthy sibling.
    let bind_a_bad_ep = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", admin_hdr),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{
                "tenant_id": 10,
                "hostname": "shop.apps.rvisor.local",
                "target": {{
                    "kind": "replica_pool",
                    "service_id": "web",
                    "tenant_id": 10,
                    "network_id": 10,
                    "scale_from_zero": true,
                    "replicas": [{{
                        "job_id": "{job_a}",
                        "endpoint": "malformed-not-a-sockaddr",
                        "state": "ready",
                        "reported_load_score": 0
                    }}]
                }}
            }}"#
        ),
    );
    assert_eq!(bind_a_bad_ep.status, 201, "body={}", bind_a_bad_ep.body);

    let bind_a_sibling = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", admin_hdr),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{
                "tenant_id": 10,
                "hostname": "shop-eu.apps.rvisor.local",
                "target": {{
                    "kind": "replica_pool",
                    "service_id": "web",
                    "tenant_id": 10,
                    "network_id": 10,
                    "scale_from_zero": true,
                    "replicas": [{{
                        "job_id": "{job_a}",
                        "endpoint": "127.0.0.1:28080",
                        "state": "ready",
                        "reported_load_score": 10
                    }}]
                }}
            }}"#
        ),
    );
    assert_eq!(bind_a_sibling.status, 201, "body={}", bind_a_sibling.body);

    let wake_ok = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/wakeup",
        &[
            ("Authorization", admin_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"service_id":"web","timeout_ms":500}"#,
    );
    assert_eq!(wake_ok.status, 200, "body={}", wake_ok.body);
    assert_eq!(
        extract_json_str(&wake_ok.body, "endpoint").as_deref(),
        Some("127.0.0.1:28080")
    );
    assert_eq!(extract_json_str(&wake_ok.body, "job_id"), Some(job_a));
    drop(api);

    // 4. Wakeup timeout_ms is clamped to MAX_WAKEUP_TIMEOUT_MS before invoking custom handlers.
    struct TimeoutRecordingWakeup {
        observed_timeout_ms: AtomicU64,
    }
    impl IngressWakeupHandler for TimeoutRecordingWakeup {
        fn wakeup_service(
            &self,
            request: &IngressWakeupRequest,
            ingress: &IngressDirectory,
        ) -> Result<IngressWakeupResult, IngressWakeupError> {
            self.observed_timeout_ms
                .store(request.timeout.as_millis() as u64, Ordering::Release);
            Ok(IngressWakeupResult {
                ready: true,
                endpoint: "127.0.0.1:28081".parse().unwrap(),
                job_id: JobId::new(0, 1),
                directory_version: ingress.directory_version(),
            })
        }
    }

    let recorder = Arc::new(TimeoutRecordingWakeup {
        observed_timeout_ms: AtomicU64::new(0),
    });
    let api_clamp = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
        )
        .with_api_key(Some("admin-clamp".into()))
        .with_ingress_wakeup_handler(Arc::clone(&recorder) as Arc<dyn IngressWakeupHandler>),
    )
    .expect("start clamp api");

    let clamp_resp = http_send(
        api_clamp.internal_addr(),
        "POST",
        "/internal/v1/ingress/wakeup",
        &[
            ("Authorization", "Bearer admin-clamp"),
            ("Content-Type", "application/json"),
        ],
        &format!(r#"{{"service_id":"svc-clamp","timeout_ms":{}}}"#, u64::MAX),
    );
    assert_eq!(clamp_resp.status, 200, "body={}", clamp_resp.body);
    assert_eq!(
        recorder.observed_timeout_ms.load(Ordering::Acquire),
        MAX_WAKEUP_TIMEOUT_MS
    );
}

#[test]
fn internal_ingress_wildcard_cert_rotation_and_sign_guards() {
    let sha256_b64 = test_b64_encode(
        &build_tls13_server_cert_verify_payload(&[0x77; 32]).expect("valid RFC 8446 payload"),
    );

    // 1. Platform wildcard cert rotation to cert_id != 1 over HTTP + oversized payload_b64 pre-check.
    let signer = Arc::new(RecordingRemoteSigner::new());
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
        )
        .with_api_key(Some("admin-rot".into()))
        .with_ingress_signer_token(Some("signer-rot".into()))
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap())
        .with_ingress_remote_signer(Arc::clone(&signer) as Arc<dyn IngressRemoteSigner>),
    )
    .expect("start rotation api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();
    let admin_hdr = "Bearer admin-rot";
    let signer_hdr = "Bearer signer-rot";

    // Upload initial wildcard cert via internal wildcard-certs endpoint (server allocates cert_id = 1).
    let wc1 = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/wildcard-certs",
        &[
            ("Authorization", admin_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"cert_chain_pem":"-----BEGIN CERTIFICATE-----\nWILD-V1\n-----END CERTIFICATE-----\n","private_key":"WILD-KEY-V1"}"#,
    );
    assert_eq!(wc1.status, 201, "body={}", wc1.body);
    let wc1_str = extract_json_str(&wc1.body, "cert_id").expect("opaque cert_id");
    let wc1_id =
        rvisor_common::id::parse_opaque_id_u64(rvisor_common::id::ID_PREFIX_CERT, &wc1_str)
            .expect("decode wc1 cert_id");
    assert_eq!(wc1_id, 1);

    let created_sb = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", admin_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"tenant_id":10,"spec_digest":"1111111111111111111111111111111111111111111111111111111111111111","wait":false}"#,
    );
    assert_eq!(created_sb.status, 201, "body={}", created_sb.body);
    let rot_job_id = extract_json_str(&created_sb.body, "job_id").expect("created job_id");

    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/ingress/routes",
            &[
                ("Authorization", admin_hdr),
                ("Content-Type", "application/json"),
            ],
            &format!(
                r#"{{"hostname":"rot.apps.rvisor.local","tenant_id":10,"job_id":"{rot_job_id}","network_id":10}}"#
            ),
        )
        .status,
        201
    );

    let lookup_v1 = http_send(
        int_addr,
        "GET",
        "/internal/v1/ingress/lookup?host=rot.apps.rvisor.local",
        &[("Authorization", admin_hdr)],
        "",
    );
    assert_eq!(lookup_v1.status, 200, "body={}", lookup_v1.body);
    assert_eq!(extract_json_u64(&lookup_v1.body, "cert_id"), Some(1));
    let ver_v1 = extract_json_u64(&lookup_v1.body, "directory_version").unwrap();

    let fetch_v1 = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/certs/fetch",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"rot.apps.rvisor.local","tenant_id":0,"cert_id":1}"#,
    );
    assert_eq!(fetch_v1.status, 200, "body={}", fetch_v1.body);
    assert_eq!(
        test_b64_decode(&extract_json_str(&fetch_v1.body, "private_key_b64").unwrap()),
        b"WILD-KEY-V1"
    );

    // Rotate platform wildcard cert to cert_id = 2 via POST /internal/v1/ingress/wildcard-certs!
    let wc2 = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/wildcard-certs",
        &[
            ("Authorization", admin_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"cert_chain_pem":"-----BEGIN CERTIFICATE-----\nWILD-V2\n-----END CERTIFICATE-----\n","private_key":"WILD-KEY-V2"}"#,
    );
    assert_eq!(wc2.status, 201, "body={}", wc2.body);
    let wc2_str = extract_json_str(&wc2.body, "cert_id").expect("opaque cert_id");
    let wc2_id =
        rvisor_common::id::parse_opaque_id_u64(rvisor_common::id::ID_PREFIX_CERT, &wc2_str)
            .expect("decode wc2 cert_id");
    assert_eq!(wc2_id, 2);

    let lookup_v2 = http_send(
        int_addr,
        "GET",
        "/internal/v1/ingress/lookup?host=rot.apps.rvisor.local",
        &[("Authorization", admin_hdr)],
        "",
    );
    assert_eq!(lookup_v2.status, 200, "body={}", lookup_v2.body);
    assert_eq!(extract_json_u64(&lookup_v2.body, "cert_id"), Some(2));
    assert!(
        extract_json_u64(&lookup_v2.body, "directory_version").unwrap() > ver_v1,
        "wildcard rotation must advance directory_version"
    );

    // Cert fetch and remote sign for cert_id = 2 succeed with WILD-KEY-V2; stale cert_id = 1 returns 404.
    let fetch_v2 = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/certs/fetch",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"rot.apps.rvisor.local","tenant_id":0,"cert_id":2}"#,
    );
    assert_eq!(fetch_v2.status, 200, "body={}", fetch_v2.body);
    assert_eq!(extract_json_u64(&fetch_v2.body, "cert_id"), Some(2));
    assert_eq!(
        test_b64_decode(&extract_json_str(&fetch_v2.body, "private_key_b64").unwrap()),
        b"WILD-KEY-V2"
    );

    let sign_v2 = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/sign",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"rot.apps.rvisor.local","tenant_id":10,"cert_id":2,"scheme":"ecdsa_p256_sha256","payload_b64":"{sha256_b64}"}}"#
        ),
    );
    assert_eq!(sign_v2.status, 200, "body={}", sign_v2.body);
    let sig_v2 = test_b64_decode(&extract_json_str(&sign_v2.body, "signature_b64").unwrap());
    assert_eq!(sig_v2[1], 2);

    let stale_v1 = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/certs/fetch",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"rot.apps.rvisor.local","tenant_id":0,"cert_id":1}"#,
    );
    assert_eq!(stale_v1.status, 404, "body={}", stale_v1.body);
    assert_eq!(
        extract_json_str(&stale_v1.body, "error").as_deref(),
        Some("cert_not_found")
    );

    // Oversized payload_b64 (8 KiB) is rejected immediately with 400 invalid_signing_payload.
    let huge_b64 = "A".repeat(8192);
    let calls_before = signer.calls();
    let oversized = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/sign",
        &[
            ("Authorization", signer_hdr),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"rot.apps.rvisor.local","tenant_id":10,"cert_id":2,"scheme":"ecdsa_p256_sha256","payload_b64":"{huge_b64}"}}"#
        ),
    );
    assert_eq!(oversized.status, 400, "body={}", oversized.body);
    assert_eq!(
        extract_json_str(&oversized.body, "error").as_deref(),
        Some("invalid_signing_payload")
    );
    assert_eq!(signer.calls(), calls_before);
    drop(api);

    // 2. Unconfigured signer returns 503 BEFORE consuming SignRateLimiter tokens (burst=1).
    let api_unconf = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
        )
        .with_ingress_signer_token(Some("signer-unconf-rl".into()))
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap())
        .with_ingress_sign_rate_limit(IngressSignRateLimit::new(1, 1)),
    )
    .expect("start unconf rl api");
    api_unconf
        .certs()
        .store_wildcard_certificate(
            1,
            "apps.rvisor.local",
            "-----BEGIN CERTIFICATE-----\nW\n-----END CERTIFICATE-----\n".to_owned(),
            PrivateKeyBytes::new(b"KEY"),
            None,
        )
        .unwrap();
    api_unconf
        .ingress()
        .upsert_route(
            10,
            true,
            "unconf.apps.rvisor.local",
            ExposureMode::SharedProxy,
            IngressTarget::SingleJob {
                job_id: JobId::new(0, 1),
                network_id: 10,
                port: 8443,
                tls_mode: rvisor_infra_api::IngressTlsMode::Terminate,
                auth_mode: Default::default(),
            },
            None,
        )
        .unwrap();

    for i in 0..5 {
        let r = http_send(
            api_unconf.internal_addr(),
            "POST",
            "/internal/v1/ingress/sign",
            &[
                ("Authorization", "Bearer signer-unconf-rl"),
                ("Content-Type", "application/json"),
            ],
            &format!(
                r#"{{"hostname":"unconf.apps.rvisor.local","tenant_id":10,"cert_id":1,"scheme":"ecdsa_p256_sha256","payload_b64":"{sha256_b64}"}}"#
            ),
        );
        assert_eq!(
            r.status, 503,
            "attempt {i}: unconfigured signer must return 503 without burning rate-limit tokens, got {}: {}",
            r.status, r.body
        );
        assert_eq!(
            extract_json_str(&r.body, "error").as_deref(),
            Some("signer_not_configured")
        );
    }
}
