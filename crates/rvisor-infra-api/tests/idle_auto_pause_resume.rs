#![forbid(unsafe_code)]

//! End-to-end integration tests for Issue #2891 (control-plane API half):
//! - Per-sandbox `idle_timeout_ms`, `auto_pause`, and `auto_resume` validation and views
//! - RAII `ActivityGuard` preventing idle auto-pause while an operation is in-flight
//! - Automatic `SnapshotMode::Stop` via `sweep_idle_pauses_once`
//! - `GET /internal/v1/ingress/lookup` emitting `owner_job_id` + `auto_resume: true`
//! - `POST /v1/sandboxes/<id>/resume?wait=false` and `POST /internal/v1/sandboxes/<id>/resume?wait=false`
//!   returning `201` on resume and `409` with `"error":"already_live"` when already live.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, MAX_IDLE_TIMEOUT_MS, MIN_IDLE_TIMEOUT_MS, TenantQuotaMode,
    TenantRecord, TenantRegistry, TierQuota,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{JobState, LogServer, ReadyReport, ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, ExitReason, FrameHeader, HashAlgorithm, HostArch, JobId,
    LeaderTerm, LeaseTerm, PlacementEpoch, PlacementRecord, SnapshotMode, SnapshotParts,
    SnapshotRequest, SnapshotResponse, SnapshotStatus, TerminateResponse, TerminateStatus,
    WorkerMessage,
};

const TERM: LeaderTerm = LeaderTerm(3);
const WORKER_ID: u64 = 77;
const MANIFEST: [u8; 32] = [0xcd; 32];
const ADMIN_KEY: &str = "admin-idle-pause-key";
const TENANT_KEY: &str = "tenant-idle-pause-key-0123456789";
const TENANT_ID: u64 = 10;

struct MockWorker {
    addr: SocketAddr,
    snapshots: Arc<Mutex<Vec<SnapshotRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockWorker {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock worker");
        let addr = listener.local_addr().expect("worker local_addr");
        listener.set_nonblocking(true).expect("set nonblocking");
        let snapshots = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let snaps = Arc::clone(&snapshots);
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                let mut stream = match listener.accept() {
                    Ok((s, _)) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
                if stream.read_exact(&mut hdr_buf).is_err() {
                    continue;
                }
                let Ok(hdr) = FrameHeader::decode(&hdr_buf) else {
                    continue;
                };
                let mut full = hdr_buf.to_vec();
                let mut payload = vec![0u8; hdr.payload_len as usize];
                if stream.read_exact(&mut payload).is_err() {
                    continue;
                }
                full.extend_from_slice(&payload);
                let Ok((_, msg)) = WorkerMessage::decode_frame(&full) else {
                    continue;
                };
                let reply = match msg {
                    WorkerMessage::SnapshotRequest(req) => {
                        snaps.lock().unwrap().push(req);
                        WorkerMessage::SnapshotResponse(SnapshotResponse {
                            job_id: req.job_id,
                            epoch: req.epoch,
                            status: SnapshotStatus::Committed,
                            captured_parts: req.parts,
                            manifest: BlobId::new(
                                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                                MANIFEST,
                            ),
                            dirty_bytes: 0,
                            message: "Committed".to_owned(),
                            vivid_cpu_tag: None,
                            vivid_machine_view_digest: [0; 32],
                        })
                    }
                    WorkerMessage::TerminateRequest(req) => {
                        WorkerMessage::TerminateResponse(TerminateResponse {
                            job_id: req.job_id,
                            status: TerminateStatus::Delivered,
                        })
                    }
                    other => panic!("unexpected worker message: {other:?}"),
                };
                let wire = reply
                    .encode_frame(hdr.correlation_id)
                    .expect("encode worker reply");
                let _ = stream.write_all(&wire);
            }
        });

        Self {
            addr,
            snapshots,
            stop,
            handle: Some(handle),
        }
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

struct TestStack {
    log: SharedShardLog,
    _log_server: LogServer,
    worker: MockWorker,
    api: ApiServer,
    clock: Arc<AtomicU64>,
}

impl TestStack {
    fn start(initial_now_ms: u64) -> Self {
        let log = SharedShardLog::new(ShardLog::in_memory(0, TERM));
        let log_server = LogServer::bind("127.0.0.1:0", log.clone()).expect("bind log server");
        let worker = MockWorker::start();
        log.register_worker(WorkerSummary {
            worker_id: WORKER_ID,
            identity: "worker-idle-77".into(),
            spiffe_uri: String::new(),
            listen_addr: worker.addr.to_string(),
            tunnel_addr: String::new(),
            arch: HostArch::X86_64,
            lease_term: LeaseTerm(9),
            total_cpu_millis: 8000,
            free_cpu_millis: 8000,
            total_memory_mib: 16384,
            free_memory_mib: 16384,
            reclaimable: false,
            draining: false,
            active_jobs: 0,
        });

        let registry = TenantRegistry::new();
        let mut tenant = TenantRecord::new(TENANT_ID, "tenant-idle", TenantQuotaMode::HomeShard);
        tenant.on_demand = TierQuota::unlimited();
        tenant.spot = TierQuota::unlimited();
        registry.create_tenant(tenant).expect("create tenant");
        registry
            .register_api_key(TENANT_ID, "default", TENANT_KEY)
            .expect("register tenant key");

        let clock = Arc::new(AtomicU64::new(initial_now_ms));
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

        let api = ApiServer::start(cfg).expect("start api");
        Self {
            log,
            _log_server: log_server,
            worker,
            api,
            clock,
        }
    }

    fn set_now_ms(&self, now_ms: u64) {
        self.clock.store(now_ms, Ordering::Release);
    }

    fn run_job(&self, job_id: JobId, epoch: u64) {
        self.log
            .append_placement(
                TERM,
                PlacementRecord::assigned(
                    job_id,
                    WORKER_ID,
                    Attempt(1),
                    PlacementEpoch(epoch),
                    0,
                    0,
                    1_000,
                ),
            )
            .expect("append placement");
        self.log.report_ready(ReadyReport {
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(epoch),
            ready: true,
            control_endpoint: "unix:///run/rvisor/w.sock".into(),
            error_code: 0,
            error_message: String::new(),
        });
    }
}

fn http_req(
    addr: SocketAddr,
    bearer: Option<&str>,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, String) {
    let mut s = TcpStream::connect(addr).expect("connect api");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let auth = bearer.map_or(String::new(), |k| format!("Authorization: Bearer {k}\r\n"));
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Accept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).expect("write request");
    let mut reader = BufReader::new(s);
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .expect("read status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse::<u16>()
        .expect("parse status");
    let mut rest = String::new();
    reader.read_to_string(&mut rest).expect("read body");
    let (_, resp_body) = rest.split_once("\r\n\r\n").unwrap_or((rest.as_str(), ""));
    (status, resp_body.trim().to_owned())
}

fn extract_json_str(body: &str, key: &str) -> String {
    let needle = format!(r#""{key}":""#);
    let start = body
        .find(&needle)
        .unwrap_or_else(|| panic!("missing `{key}` in `{body}`"))
        + needle.len();
    let end = start + body[start..].find('"').expect("closing quote");
    body[start..end].to_owned()
}

#[test]
fn idle_policy_validation_rejects_invalid_and_bare_requests() {
    let stack = TestStack::start(10_000);
    let pub_addr = stack.api.local_addr();

    // idle_timeout_ms without auto_pause=true -> 400 invalid_request
    let (status, body) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "POST",
        "/v1/sandboxes",
        r#"{"idle_timeout_ms":5000}"#,
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains(r#""error":"invalid_request""#), "{body}");

    // idle_timeout_ms with auto_pause=false -> 400 invalid_request
    let (status, body) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "POST",
        "/v1/sandboxes",
        r#"{"auto_pause":false,"idle_timeout_ms":5000}"#,
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains(r#""error":"invalid_request""#), "{body}");

    // Out-of-range idle_timeout_ms (below min and above max) -> 400 invalid_request
    let (status, body) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "POST",
        "/v1/sandboxes",
        &format!(
            r#"{{"auto_pause":true,"idle_timeout_ms":{}}}"#,
            MIN_IDLE_TIMEOUT_MS - 1
        ),
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains(r#""error":"invalid_request""#), "{body}");

    let (status, body) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "POST",
        "/v1/sandboxes",
        &format!(
            r#"{{"auto_pause":true,"idle_timeout_ms":{}}}"#,
            MAX_IDLE_TIMEOUT_MS + 1
        ),
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains(r#""error":"invalid_request""#), "{body}");

    // Non-boolean auto_pause -> 400 invalid_request
    let (status, body) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "POST",
        "/v1/sandboxes",
        r#"{"auto_pause":"yes"}"#,
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains(r#""error":"invalid_request""#), "{body}");

    // auto_pause on bare runtime (even as admin with spec_digest) -> 400 invalid_request
    let bare_body = format!(
        r#"{{"runtime":"bare","spec_digest":"{}","auto_pause":true,"idle_timeout_ms":1000}}"#,
        "aa".repeat(32)
    );
    let (status, body) = http_req(
        pub_addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/sandboxes",
        &bare_body,
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains(r#""error":"invalid_request""#), "{body}");
}

#[test]
fn idle_auto_pause_activity_guard_ingress_lookup_and_resume_lifecycle() {
    let stack = TestStack::start(100_000);
    let pub_addr = stack.api.local_addr();
    let int_addr = stack.api.internal_addr();

    // 1. Create sandbox with auto_pause=true and idle_timeout_ms=1_000 (auto_resume defaults true).
    let (status, body) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "POST",
        "/v1/sandboxes",
        r#"{"auto_pause":true,"idle_timeout_ms":1000}"#,
    );
    assert_eq!(status, 201, "{body}");
    let job_id_str = extract_json_str(&body, "job_id");
    let job_id: JobId = job_id_str.parse().expect("parse job_id");
    assert!(body.contains(r#""auto_pause":true"#), "{body}");
    assert!(body.contains(r#""auto_resume":true"#), "{body}");
    assert!(body.contains(r#""idle_timeout_ms":1000"#), "{body}");

    stack.run_job(job_id, 1);

    // 2. GET /v1/sandboxes/<id> reports idle policy fields.
    let (status, view) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "GET",
        &format!("/v1/sandboxes/{job_id}"),
        "",
    );
    assert_eq!(status, 200, "{view}");
    assert!(view.contains(r#""auto_pause":true"#), "{view}");
    assert!(view.contains(r#""auto_resume":true"#), "{view}");
    assert!(view.contains(r#""idle_timeout_ms":1000"#), "{view}");

    // Create a job-scoped tunnel for the sandbox before pausing.
    let (status, tunnel_body) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "PUT",
        &format!("/v1/sandboxes/{job_id}/tunnels/8080"),
        r#"{"auth":"token"}"#,
    );
    assert_eq!(status, 201, "{tunnel_body}");
    let tunnel_host = extract_json_str(&tunnel_body, "hostname");

    // 3. Hold an ActivityGuard across idle_timeout_ms -> sweep must NOT pause the sandbox.
    let guard = stack.api.idle_tracker().begin_activity(job_id, 100_200);
    stack.set_now_ms(105_000);
    assert_eq!(
        stack.api.sweep_idle_pauses_once(105_000),
        0,
        "in-flight activity guard must block idle auto-pause"
    );
    assert!(stack.worker.snapshots.lock().unwrap().is_empty());

    // 4. Drop guard at t=105_000 -> idle timer restarts from 105_000.
    drop(guard);
    assert_eq!(stack.api.sweep_idle_pauses_once(105_999), 0);

    // Advance past idle_timeout_ms (t=106_000) -> sweep triggers SnapshotMode::Stop cleanly!
    stack.set_now_ms(106_000);
    assert_eq!(stack.api.sweep_idle_pauses_once(106_000), 1);

    let snaps = stack.worker.snapshots.lock().unwrap().clone();
    assert_eq!(
        snaps,
        vec![SnapshotRequest {
            leader_term: TERM,
            lease_term: LeaseTerm(9),
            job_id,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        }]
    );

    let q = stack.log.query_job(job_id);
    assert_eq!(q.state, JobState::Exited);
    assert_eq!(q.exit.map(|e| e.reason), Some(ExitReason::Moved));

    let (status, view) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "GET",
        &format!("/v1/sandboxes/{job_id}"),
        "",
    );
    assert_eq!(status, 200, "{view}");
    assert!(view.contains(r#""state":"stopped""#), "{view}");

    // 5. Query GET /internal/v1/ingress/lookup?host=<tunnel_host> on internal listener.
    //    Must emit owner_job_id and auto_resume:true matching rvisor-infra-edge's parser!
    let (status, lookup_body) = http_req(
        int_addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/internal/v1/ingress/lookup?host={tunnel_host}"),
        "",
    );
    assert_eq!(status, 200, "{lookup_body}");
    assert!(
        lookup_body.contains(&format!(r#""owner_job_id":"{job_id}""#)),
        "expected owner_job_id in lookup response: {lookup_body}"
    );
    assert!(
        lookup_body.contains(r#""auto_resume":true"#),
        "expected auto_resume:true in lookup response: {lookup_body}"
    );
    assert!(
        lookup_body.contains(r#""replicas":[]"#),
        "expected empty replicas while paused: {lookup_body}"
    );

    // 6. Resume via POST /v1/sandboxes/<id>/resume?wait=false with {"wait":false} -> 201 Created.
    stack.set_now_ms(110_000);
    let (status, resume_body) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "POST",
        &format!("/v1/sandboxes/{job_id}/resume?wait=false"),
        r#"{"wait":false}"#,
    );
    assert!(
        matches!(status, 200..=202),
        "expected 200..=202 on resume, got {status}: {resume_body}"
    );
    assert_eq!(extract_json_str(&resume_body, "job_id"), job_id_str);

    // Calling resume again while already live (via both public and internal routes) -> 409 already_live!
    let (status, conflict_pub) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "POST",
        &format!("/v1/sandboxes/{job_id}/resume?wait=false"),
        r#"{"wait":false}"#,
    );
    assert_eq!(status, 409, "{conflict_pub}");
    assert!(
        conflict_pub.contains(r#""error":"already_live""#),
        "expected error=already_live, got: {conflict_pub}"
    );

    let (status, conflict_int) = http_req(
        int_addr,
        Some(ADMIN_KEY),
        "POST",
        &format!("/internal/v1/sandboxes/{job_id}/resume?wait=false"),
        r#"{"wait":false}"#,
    );
    assert_eq!(status, 409, "{conflict_int}");
    assert!(
        conflict_int.contains(r#""error":"already_live""#),
        "expected error=already_live on internal route, got: {conflict_int}"
    );

    // 7. Re-place the resumed sandbox and verify idle pause is re-armed, then DELETE unregisters it.
    stack.run_job(job_id, 2);
    assert_eq!(stack.api.sweep_idle_pauses_once(110_999), 0);
    assert_eq!(stack.api.sweep_idle_pauses_once(111_000), 1);

    let (status, del_body) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "DELETE",
        &format!("/v1/sandboxes/{job_id}"),
        "",
    );
    assert_eq!(status, 200, "{del_body}");
    assert!(
        stack.api.idle_tracker().policy_for(job_id).is_none(),
        "DELETE must unregister idle policy"
    );
}

#[test]
fn dataplane_activity_endpoint_prevents_idle_pause() {
    let stack = TestStack::start(100_000);
    let pub_addr = stack.api.local_addr();
    let int_addr = stack.api.internal_addr();

    let (status, body) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "POST",
        "/v1/sandboxes",
        r#"{"auto_pause":true,"idle_timeout_ms":2000}"#,
    );
    assert_eq!(status, 201, "{body}");
    let job_id_str = extract_json_str(&body, "job_id");
    let job_id: JobId = job_id_str.parse().expect("parse job_id");
    stack.run_job(job_id, 1);

    // Push authoritative worker dataplane activity at t=101_500 via internal admin route.
    let (status, act_body) = http_req(
        int_addr,
        Some(ADMIN_KEY),
        "POST",
        "/internal/v1/sandboxes/activity",
        &format!(r#"{{"samples":[{{"job_id":"{job_id}","last_active_ms":101500}}]}}"#),
    );
    assert_eq!(status, 200, "{act_body}");
    assert!(act_body.contains(r#""updated":1"#), "{act_body}");

    // At t=102_500 (2.5s after create, only 1.0s after dataplane activity) it must NOT pause.
    assert_eq!(stack.api.sweep_idle_pauses_once(102_500), 0);
    // At t=103_500 (2.0s after dataplane activity) it pauses cleanly.
    assert_eq!(stack.api.sweep_idle_pauses_once(103_500), 1);
}

#[test]
fn internal_sandbox_resume_enforces_router_token_scope_and_pushes_ready_tunnel_immediately() {
    let stack = TestStack::start(200_000);
    let pub_addr = stack.api.local_addr();
    let int_addr = stack.api.internal_addr();

    // Create sandbox with auto_pause + auto_resume and attach a tunnel on port 8080.
    let (status, body) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "POST",
        "/v1/sandboxes",
        r#"{"auto_pause":true,"idle_timeout_ms":1000,"auto_resume":true}"#,
    );
    assert_eq!(status, 201, "{body}");
    let job_id_str = extract_json_str(&body, "job_id");
    let job_id: JobId = job_id_str.parse().expect("parse job_id");
    stack.run_job(job_id, 1);

    let (status, tunnel_body) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "PUT",
        &format!("/v1/sandboxes/{job_id}/tunnels/8080"),
        r#"{"auth":"public"}"#,
    );
    assert_eq!(status, 201, "{tunnel_body}");
    let tunnel_host = extract_json_str(&tunnel_body, "hostname");
    let label = tunnel_host.split('.').next().expect("tunnel label");
    let service_id = format!("tunnel-{label}");

    // Idle-pause the sandbox so its tunnel has zero active replicas.
    assert_eq!(stack.api.sweep_idle_pauses_once(201_000), 1);
    let ver_while_paused = stack.api.ingress().directory_version();

    // Issue scoped router tokens: one for this tunnel's `(TENANT_ID, service_id)`,
    // one for a different service on the same tenant, and one for a different tenant.
    let good_tok = stack
        .api
        .router_tokens()
        .issue(TENANT_ID, &service_id, "edge-good", 201_000)
        .expect("issue good router token");
    let wrong_svc_tok = stack
        .api
        .router_tokens()
        .issue(TENANT_ID, "other-service", "edge-wrong-svc", 201_000)
        .expect("issue wrong service token");
    let wrong_tenant_tok = stack
        .api
        .router_tokens()
        .issue(TENANT_ID + 1, &service_id, "edge-wrong-tenant", 201_000)
        .expect("issue wrong tenant token");

    // Out-of-scope router tokens must receive 403 Forbidden.
    let (status, body) = http_req(
        int_addr,
        Some(&wrong_svc_tok.token),
        "POST",
        &format!("/internal/v1/sandboxes/{job_id}/resume?wait=false"),
        r#"{"wait":false}"#,
    );
    assert_eq!(status, 403, "{body}");

    let (status, body) = http_req(
        int_addr,
        Some(&wrong_tenant_tok.token),
        "POST",
        &format!("/internal/v1/sandboxes/{job_id}/resume?wait=false"),
        r#"{"wait":false}"#,
    );
    assert_eq!(status, 403, "{body}");

    // Non-POST with a valid router token returns 405 Method Not Allowed.
    let (status, body) = http_req(
        int_addr,
        Some(&good_tok.token),
        "GET",
        &format!("/internal/v1/sandboxes/{job_id}/resume"),
        "",
    );
    assert_eq!(status, 405, "{body}");

    // Authorized scoped router token succeeds on POST /internal/v1/sandboxes/<id>/resume?wait=false.
    stack.set_now_ms(202_000);
    let (status, resume_body) = http_req(
        int_addr,
        Some(&good_tok.token),
        "POST",
        &format!("/internal/v1/sandboxes/{job_id}/resume?wait=false"),
        r#"{"wait":false}"#,
    );
    assert!(
        matches!(status, 200..=202),
        "expected 200..=202 from scoped router resume, got {status}: {resume_body}"
    );

    // Mark the resumed sandbox Ready on the shard log; the immediate ready-push watcher
    // must bump `directory_version` and restore the Ready tunnel replica promptly without
    // waiting for a 1s periodic tunnel-watcher tick.
    stack.run_job(job_id, 2);
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while stack.api.ingress().directory_version() <= ver_while_paused
        && std::time::Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        stack.api.ingress().directory_version() > ver_while_paused,
        "immediate ready-push must bump directory_version once resumed sandbox reaches Ready"
    );
    let (status, lookup_body) = http_req(
        int_addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/internal/v1/ingress/lookup?host={tunnel_host}"),
        "",
    );
    assert_eq!(status, 200, "{lookup_body}");
    assert!(
        lookup_body.contains(r#""state":"ready""#),
        "expected tunnel replica to be re-activated as ready: {lookup_body}"
    );
}

#[test]
fn wake_on_demand_scales_function_pool_from_zero_to_one() {
    let stack = TestStack::start(300_000);
    let pub_addr = stack.api.local_addr();
    let int_addr = stack.api.internal_addr();

    // Create a 0..=4 scale-from-zero function pool.
    let create_body = format!(
        r#"{{"name":"svc-wake","spec_digest":"{}","min_replicas":0,"max_replicas":4,"target_concurrency":2}}"#,
        "ab".repeat(32)
    );
    let (status, body) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "POST",
        "/v1/functions",
        &create_body,
    );
    assert_eq!(status, 201, "{body}");

    // Register a scale_from_zero ReplicaPool ingress route for `svc-wake` with zero replicas.
    stack
        .api
        .ingress()
        .upsert_route(
            TENANT_ID,
            true,
            "svc-wake.apps.rvisor.local",
            rvisor_infra_api::ExposureMode::SharedProxy,
            rvisor_infra_api::IngressTarget::ReplicaPool {
                service_id: "svc-wake".to_owned(),
                tenant_id: TENANT_ID,
                balancing_policy: rvisor_infra_api::BalancingPolicy::RoundRobin,
                scale_from_zero: true,
                drain_timeout_ms: 10_000,
                hold_timeout_ms: None,
                max_held: None,
                replicas: Vec::new(),
                auth_mode: rvisor_infra_api::ServiceAuthMode::Public,
            },
            None,
        )
        .expect("register svc-wake ingress route");

    // Non-blocking wake-on-demand (`wait: false`) must invoke live `scale_function_pool_for_wakeup`
    // and bump desired from 0 -> 1, spawning 1 replica job in the log.
    let (status, wake_body) = http_req(
        int_addr,
        Some(ADMIN_KEY),
        "POST",
        "/internal/v1/ingress/wakeup",
        r#"{"service_id":"svc-wake","queued":1,"in_flight":0,"wait":false,"timeout_ms":5000}"#,
    );
    assert_eq!(status, 202, "{wake_body}");

    let (status, fn_status) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "GET",
        "/v1/functions/svc-wake/status",
        "",
    );
    assert_eq!(status, 200, "{fn_status}");
    assert!(
        fn_status.contains(r#""desired":1"#),
        "expected 0->1 wake scale-up in function status: {fn_status}"
    );
    assert!(
        fn_status.contains(r#""starting":1"#),
        "expected 1 starting replica after wake scale-up: {fn_status}"
    );

    // A second identical wake post while 1 replica is already starting must be idempotent.
    let (status, wake_body2) = http_req(
        int_addr,
        Some(ADMIN_KEY),
        "POST",
        "/internal/v1/ingress/wakeup",
        r#"{"service_id":"svc-wake","queued":1,"in_flight":0,"wait":false,"timeout_ms":5000}"#,
    );
    assert_eq!(status, 202, "{wake_body2}");
    let (status, fn_status2) = http_req(
        pub_addr,
        Some(TENANT_KEY),
        "GET",
        "/v1/functions/svc-wake/status",
        "",
    );
    assert_eq!(status, 200, "{fn_status2}");
    assert!(
        fn_status2.contains(r#""desired":1"#),
        "expected idempotent desired=1: {fn_status2}"
    );
}
