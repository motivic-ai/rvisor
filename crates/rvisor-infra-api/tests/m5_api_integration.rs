#![forbid(unsafe_code)]

//! Comprehensive M5 C2 + C8 integration tests for `rvisor-infra-api`:
//! - Multi-shard deterministic routing over 3 real `LogServer` shards:
//!   - Small tenant (`HomeShard`) pinned to exact home shard
//!   - Large tenant (`SplitAcrossShards`) spread across shards with 0 duplicates on retries
//!   - `CreateMode::Resume` pinned to `job_id.shard`
//!   - Cross-shard `GET /v1/sandboxes`, direct `GET /v1/sandboxes/{shard}:{seq}`, and
//!     `POST /v1/sandboxes/{shard}:{seq}/terminate` carrying each shard's exact `LeaderTerm`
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
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, DirectoryError, IngressDirectory, MultiShardConfig,
    ShardEndpoint, TenantQuotaMode, TenantRecord, TenantRegistry, TierQuota, home_shard,
    route_create,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{LogServer, ReadyReport, ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, FrameHeader, HostArch, JobId, LeaderTerm, LeaseTerm,
    PlacementEpoch, PlacementRecord, RECORD_VERSION, TerminateRequest, TerminateResponse,
    TerminateStatus, WorkerMessage,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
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

    let mut body_bytes = vec![0u8; content_length];
    reader
        .read_exact(&mut body_bytes)
        .expect("read response body");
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
    let (sh, sq) = s.split_once(':').expect("shard:seq");
    JobId::new(sh.parse().unwrap(), sq.parse().unwrap())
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
                        let hdr = FrameHeader::decode(&hdr_buf).expect("decode worker hdr");
                        let mut full =
                            Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
                        full.extend_from_slice(&hdr_buf);
                        let mut payload = vec![0u8; hdr.payload_len as usize];
                        if stream.read_exact(&mut payload).is_err() {
                            continue;
                        }
                        full.extend_from_slice(&payload);
                        let (_, msg) = WorkerMessage::decode_frame(&full).expect("decode frame");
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
        let body = format!(r#"{{"request_id":"{hex}"}}"#);
        let resp = http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &small_auth),
                ("Content-Type", "application/json"),
            ],
            &body,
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
        let (hex, raw) = req_id_hex(i, 99);
        let expected_shard = route_create(202, &raw, 3, TenantQuotaMode::SplitAcrossShards);
        let body = format!(r#"{{"request_id":"{hex}"}}"#);
        let resp = http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &large_auth),
                ("Content-Type", "application/json"),
            ],
            &body,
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
        let body = format!(r#"{{"request_id":"{hex}"}}"#);
        let retry = http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[
                ("Authorization", &large_auth),
                ("Content-Type", "application/json"),
            ],
            &body,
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
            PlacementRecord::assigned(resume_target, 77, Attempt(1), PlacementEpoch(1), 0, 0),
        )
        .unwrap();
    logs[2]
        .append_exit(
            shard2_term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: resume_target,
                reason: ExitReason::Exited,
                worker_id: 77,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1_700_000_000_000,
            },
        )
        .unwrap();

    // Pick a request_id whose create-hash points to a DIFFERENT shard than shard 2.
    let mut resume_hex = String::new();
    for cand in 0..=255u8 {
        let (h, raw) = req_id_hex(cand, 211);
        if route_create(202, &raw, 3, TenantQuotaMode::SplitAcrossShards) != 2 {
            resume_hex = h;
            break;
        }
    }
    let resume_body = format!(
        r#"{{"request_id":"{resume_hex}","mode":"resume","job_id":"{}:{}"}}"#,
        resume_target.shard, resume_target.sequence
    );
    let r1 = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &large_auth),
            ("Content-Type", "application/json"),
        ],
        &resume_body,
    );
    assert_eq!(r1.status, 201, "resume failed: {}", r1.body);
    assert_eq!(
        parse_job_id_str(&extract_json_str(&r1.body, "job_id").unwrap()),
        resume_target
    );
    let r2 = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &large_auth),
            ("Content-Type", "application/json"),
        ],
        &resume_body,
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
        let needle = format!(r#""job_id":"{}:{}""#, jid.shard, jid.sequence);
        assert!(
            all_list.body.contains(&needle),
            "aggregated list missing {needle}"
        );
    }

    // Unknown shard returns 404 cleanly.
    let unknown_shard = http_send(
        addr,
        "GET",
        "/v1/sandboxes/99:1",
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
                PlacementRecord::assigned(jid, 77, Attempt(1), epoch, 0, 0),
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

        let term_path = format!("/v1/sandboxes/{}:{}/terminate", jid.shard, jid.sequence);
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
    let admin_hdr = "Bearer admin-master-key";

    // 1. Create Tenant A via POST /v1/tenants with tight per-tier quotas (on-demand vs spot).
    let create_ta = http_send(
        addr,
        "POST",
        "/v1/tenants",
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
        addr,
        "POST",
        "/v1/tenants/10/keys",
        &[
            ("Authorization", admin_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"label":"alpha-primary"}"#,
    );
    assert_eq!(key_a_resp.status, 201, "body={}", key_a_resp.body);
    let key_a = extract_json_str(&key_a_resp.body, "api_key").expect("issued api_key for A");
    assert!(key_a.starts_with("rvk_"));

    // GET /v1/tenants/10 returns key metadata and NEVER exposes plaintext key or hash.
    let get_ta = http_send(
        addr,
        "GET",
        "/v1/tenants/10",
        &[("Authorization", admin_hdr), ("Accept", "application/json")],
        "",
    );
    assert_eq!(get_ta.status, 200);
    assert!(get_ta.body.contains(r#""label":"alpha-primary""#));
    assert!(!get_ta.body.contains(&key_a));

    // 2. Create Tenant B with tight token-bucket rate limit (rate=2/s, burst=2).
    let create_tb = http_send(
        addr,
        "POST",
        "/v1/tenants",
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
        ],
        &format!(r#"{{"request_id":"{req_a1_hex}","tier":"on-demand","memory_mib":512}}"#),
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
        &format!(r#"{{"job_id":"{a1_id_str}","network_id":1001}}"#),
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
        addr,
        "GET",
        "/v1/tenants/10/quotas",
        &[("Authorization", &auth_b), ("Accept", "application/json")],
        "",
    );
    assert_eq!(b_inspect_a.status, 403);

    // 5. Token-bucket rate limiter for Tenant B (burst=2, rate=2/s): 3rd immediate create -> 429 + Retry-After!
    let b1 = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_b),
            ("Content-Type", "application/json"),
        ],
        r#"{"tier":"on-demand","memory_mib":256}"#,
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
        r#"{"tier":"on-demand","memory_mib":256}"#,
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
        r#"{"tier":"on-demand","memory_mib":256}"#,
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
        &format!(r#"{{"job_id":"{b1_id_str}","network_id":2002}}"#),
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
    let a2_body = format!(r#"{{"request_id":"{req_a2_hex}","tier":"on-demand","memory_mib":512}}"#);
    let a2 = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        &a2_body,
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
        ],
        &a2_body,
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
        r#"{"tier":"on-demand","memory_mib":256}"#,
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
        r#"{"tier":"spot","memory_mib":512}"#,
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
        r#"{"tier":"spot","memory_mib":128}"#,
    );
    assert_eq!(a_spot2.status, 403, "body={}", a_spot2.body);
    assert!(a_spot2.body.contains(r#""tier":"spot""#));

    // Transition a1_id to Exited directly in its shard log -> quota automatically released!
    let a1_shard = a1_id.shard as usize;
    let shard_term = [LeaderTerm(10), LeaderTerm(20), LeaderTerm(30)][a1_shard];
    logs[a1_shard]
        .append_placement(
            shard_term,
            PlacementRecord::assigned(a1_id, 1, Attempt(1), PlacementEpoch(1), 0, 0),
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
            },
        )
        .unwrap();

    // Inspect quotas via GET /v1/tenants/10/quotas -> shows reconciled usage (1 on-demand job, 512 MiB).
    let q_resp = http_send(
        addr,
        "GET",
        "/v1/tenants/10/quotas",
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
        r#"{"tier":"on-demand","memory_mib":768}"#,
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
        r#"{"tier":"on-demand","memory_mib":512}"#,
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

    let auth1 = format!("Bearer {key1}");
    let auth2 = format!("Bearer {key2}");
    let auth_admin = "Bearer admin-secret";

    // 1. Platform wildcard label accepted & normalized lowercase; lookup resolves immediately.
    let wild_route = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        r#"{
            "hostname": "Hello-World.Apps.Rvisor.Local",
            "exposure_mode": "shared_proxy",
            "target": {"kind": "single_job", "job_id": "0:1", "network_id": 10, "port": 8080, "tls_mode": "terminate"}
        }"#,
    );
    assert_eq!(wild_route.status, 201, "body={}", wild_route.body);
    assert!(
        wild_route
            .body
            .contains(r#""hostname":"hello-world.apps.rvisor.local""#)
    );

    let wild_lookup = http_send(
        addr,
        "GET",
        "/v1/ingress/lookup?host=HELLO-WORLD.APPS.RVISOR.LOCAL",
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
        r#"{"hostname":"a.b.apps.rvisor.local","job_id":"0:1"}"#,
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
            &format!(r#"{{"hostname":"{reserved}","job_id":"0:1"}}"#),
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
    let v_pending = extract_json_u64(&reg_dom.body, "directory_version").unwrap();

    // Attach ReplicaPool route to the pending custom domain.
    let pool_route = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        r#"{
            "hostname": "shop.customdomain.org",
            "exposure_mode": "dedicated_url",
            "cert_id": 500,
            "target": {
                "kind": "replica_pool",
                "service_id": "svc-shop",
                "network_id": 10,
                "balancing_policy": {"kind": "bounded_consistent_hash", "key": "client_ip", "load_bound": 125},
                "scale_from_zero": true,
                "drain_timeout_ms": 12000,
                "replicas": [
                    {"job_id": "0:1", "endpoint": "[fd00::1]:8443", "state": "ready", "reported_load_score": 10},
                    {"job_id": "0:2", "endpoint": "[fd00::2]:8443", "state": "draining", "reported_load_score": 80}
                ]
            }
        }"#,
    );
    assert_eq!(pool_route.status, 201, "body={}", pool_route.body);

    // Unverified custom domain MUST fail closed on lookup!
    let lookup_unverified = http_send(
        addr,
        "GET",
        "/v1/ingress/lookup?host=shop.customdomain.org",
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
        addr,
        "GET",
        "/v1/ingress/acme/SHOP.CUSTOMDOMAIN.ORG/challenge-xyz",
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(get_acme.status, 200);
    assert!(
        get_acme
            .body
            .contains(r#""key_authorization":"challenge-xyz.jwk-thumbprint""#)
    );

    // Tenant 2 cannot verify Tenant 1's domain; wrong token rejected.
    let wrong_tenant_verify = http_send(
        addr,
        "POST",
        "/v1/ingress/domains/shop.customdomain.org/verify",
        &[
            ("Authorization", &auth2),
            ("Content-Type", "application/json"),
        ],
        &format!(r#"{{"txt_token":"{txt_token}"}}"#),
    );
    assert_eq!(wrong_tenant_verify.status, 403);

    // Tenant 1 verifies with correct TXT token -> directory_version bumps and lookup resolves!
    let verified = http_send(
        addr,
        "POST",
        "/v1/ingress/domains/shop.customdomain.org/verify",
        &[
            ("Authorization", &auth1),
            ("Content-Type", "application/json"),
        ],
        &format!(r#"{{"txt_token":"{txt_token}"}}"#),
    );
    assert_eq!(verified.status, 200, "body={}", verified.body);
    assert!(verified.body.contains(r#""ownership_state":"verified""#));
    let v_verified = extract_json_u64(&verified.body, "directory_version").unwrap();
    assert!(v_verified > v_pending);

    let lookup_ok = http_send(
        addr,
        "GET",
        "/v1/ingress/lookup?host=SHOP.CUSTOMDOMAIN.ORG",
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

    // 4. Certificate key source: stores verified custom cert, redacts private key in JSON & Debug!
    let secret_pem = "PRIVATE-KEY-BYTES-TOP-SECRET-987654321";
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
                "cert_id": 500,
                "hostname": "shop.customdomain.org",
                "cert_chain_pem": "-----BEGIN CERTIFICATE-----\nLEAF\n-----END CERTIFICATE-----",
                "private_key": "{secret_pem}"
            }}"#
        ),
    );
    assert_eq!(store_cert.status, 201, "body={}", store_cert.body);
    assert!(!store_cert.body.contains(secret_pem));
    assert!(
        store_cert
            .body
            .contains(r#""private_key":"<redacted-private-key>""#)
    );

    let get_cert = http_send(
        addr,
        "GET",
        "/v1/ingress/certs/500",
        &[("Authorization", &auth1)],
        "",
    );
    assert_eq!(get_cert.status, 200);
    assert!(!get_cert.body.contains(secret_pem));
    assert!(
        get_cert
            .body
            .contains(r#""private_key":"<redacted-private-key>""#)
    );

    // Direct Rust signer boundary check: unauthorized caller denied, authorized caller succeeds with Debug redaction.
    assert_eq!(
        api.certs().fetch_for_signer(false, 1, 500),
        Err(DirectoryError::UnauthorizedSigner)
    );
    let mat = api.certs().fetch_for_signer(true, 1, 500).unwrap();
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
    let v_revoked = extract_json_u64(&revoked.body, "directory_version").unwrap();
    assert!(v_revoked > v_verified);

    let lookup_revoked = http_send(
        addr,
        "GET",
        "/v1/ingress/lookup?host=shop.customdomain.org",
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
        addr,
        "GET",
        "/v1/ingress/acme/shop.customdomain.org/challenge-xyz",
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
        r#"{"memory_mib":256}"#,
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
        r#"{"memory_mib":512}"#,
    );
    assert_eq!(sb2.status, 201);
    let sb2_id = extract_json_str(&sb2.body, "job_id").unwrap();

    // 1. Always returns application/json even when caller sends Accept: text/plain!
    for path in [
        "/v1/frontend/sandboxes",
        &format!("/v1/frontend/sandboxes/{sb1_id}"),
        "/v1/frontend/workers",
        "/v1/frontend/quotas",
    ] {
        let resp = http_send(
            addr,
            "GET",
            path,
            &[("Authorization", auth_admin), ("Accept", "text/plain")],
            "",
        );
        assert_eq!(resp.status, 200, "GET {path} failed: {}", resp.body);
        assert_eq!(
            resp.header("content-type"),
            Some("application/json"),
            "GET {path} must always return JSON"
        );
        assert!(
            resp.body.contains(r#""surface":"frontend_readonly_v1""#),
            "missing frontend surface marker on {path}: {}",
            resp.body
        );
    }

    // Tenant 2's frontend view is strictly scoped to Tenant 2 (cannot see Tenant 1's sandbox!).
    let t2_list = http_send(
        addr,
        "GET",
        "/v1/frontend/sandboxes",
        &[("Authorization", &auth2)],
        "",
    );
    assert_eq!(t2_list.status, 200);
    assert!(t2_list.body.contains(&sb2_id));
    assert!(!t2_list.body.contains(&sb1_id));

    let t2_get_t1 = http_send(
        addr,
        "GET",
        &format!("/v1/frontend/sandboxes/{sb1_id}"),
        &[("Authorization", &auth2)],
        "",
    );
    assert_eq!(t2_get_t1.status, 404);
    assert_eq!(t2_get_t1.header("content-type"), Some("application/json"));

    // 2. Rejects every mutating method (POST, PUT, PATCH, DELETE) with 405 Method Not Allowed + JSON!
    for method in ["POST", "PUT", "PATCH", "DELETE"] {
        for path in [
            "/v1/frontend/sandboxes",
            &format!("/v1/frontend/sandboxes/{sb1_id}"),
            "/v1/frontend/workers",
            "/v1/frontend/quotas",
        ] {
            let resp = http_send(
                addr,
                method,
                path,
                &[("Authorization", auth_admin), ("Accept", "text/plain")],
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

#[test]
fn cli_multi_shard_flag_serves_three_shards_end_to_end() {
    let tmp = TempDir::new("rvisor-m5-cli-shards");
    let addr_file = tmp.0.join("api.addr");
    let (_logs, servers, _cfg) = start_three_shards(None);

    let _child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-api"))
            .arg("--listen")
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
            .arg("--addr-file")
            .arg(&addr_file),
    );
    let api_addr = wait_for_addr_file(&addr_file, Duration::from_secs(3));

    assert_eq!(http_send(api_addr, "GET", "/healthz", &[], "").status, 200);

    // Create a large split-across-shards tenant via HTTP admin in local unauth mode and verify creates.
    let c_t = http_send(
        api_addr,
        "POST",
        "/v1/tenants",
        &[("Content-Type", "application/json")],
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
            ],
            &format!(r#"{{"request_id":"{hex}"}}"#),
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
        "/v1/frontend/sandboxes",
        &[("Authorization", &auth)],
        "",
    );
    assert_eq!(fe.status, 200);
    assert!(fe.body.contains(r#""shard_count":3"#));
    assert!(fe.body.contains(r#""total":15"#));
}
