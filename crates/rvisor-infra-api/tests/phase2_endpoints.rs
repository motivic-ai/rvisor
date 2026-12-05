#![forbid(unsafe_code)]

//! Phase 2 `rvisor-infra-api` endpoint tests:
//! 1. `X-Rvisor-Binary-Version` response header and `GET /internal/v1/version` on the internal listener.
//! 2. `POST /v1/sandboxes/<id>/attach-ticket` Ed25519 direct-attach ticket issuance (`#794`, `#799`).
//! 3. `#402` API completion: `last_snapshot_id` on `GET /v1/sandboxes/<id>`, idempotent stop retry,
//!    resume defaulting to `last_snapshot_id`, and `DELETE /v1/snapshots/<snap_id>`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry, TierQuota,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{CURRENT_SHARD_SM_VERSION, LogServer, ShardLog, SharedShardLog};
use rvisor_infra_svid::{
    AttachTicketIssuer, AttachTicketKeyPair, AttachTicketKind, AttachTicketVerifier,
    AttachTicketVerifyOptions,
};
use rvisor_protocol::{
    Attempt, BINARY_VERSION, BINARY_VERSION_TAG, BlobClass, BlobId, BlobTag, ExitReason,
    ExitRecord, FrameHeader, HashAlgorithm, HostArch, JobId, LeaderTerm, LeaseTerm,
    PROTOCOL_VERSION, PlacementEpoch, PlacementRecord, RECORD_VERSION, SnapshotParts,
    SnapshotRequest, SnapshotResponse, SnapshotStatus, WorkerMessage,
};

const TERM: LeaderTerm = LeaderTerm(5);
const WORKER_ID: u64 = 42;
const ADMIN_KEY: &str = "phase2-admin-key";
const KEY_A: &str = "phase2-tenant-a-key-0123456789ab";
const KEY_B: &str = "phase2-tenant-b-key-0123456789ab";
const TENANT_A: u64 = 10;
const TENANT_B: u64 = 20;

fn now_unix_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

struct HttpResp {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
}

fn send_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) -> HttpResp {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).expect("write request");

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse::<u16>()
        .expect("u16 status");

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).expect("header line");
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }

    let mut resp_body = String::new();
    if method != "HEAD" {
        reader.read_to_string(&mut resp_body).expect("read body");
    }
    HttpResp {
        status,
        headers,
        body: resp_body,
    }
}

fn json_str_field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!(r#""{key}":"#);
    let after = body.split_once(&needle)?.1;
    let rest = after.strip_prefix('"')?;
    Some(rest.split_once('"')?.0)
}

fn json_u64_field(body: &str, key: &str) -> Option<u64> {
    let needle = format!(r#""{key}":"#);
    let after = body.split_once(&needle)?.1;
    let end = after
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(after.len());
    after[..end].parse::<u64>().ok()
}

fn job_id_of(body: &str) -> JobId {
    let raw = json_str_field(body, "job_id").expect("job_id in JSON");
    raw.parse::<JobId>().expect("job id text")
}

struct MockWorker {
    addr: SocketAddr,
    snapshots: Arc<Mutex<Vec<SnapshotRequest>>>,
    manifest: Arc<Mutex<[u8; 32]>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockWorker {
    fn start(initial_manifest: [u8; 32]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock worker");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let snapshots = Arc::new(Mutex::new(Vec::new()));
        let manifest = Arc::new(Mutex::new(initial_manifest));
        let stop = Arc::new(AtomicBool::new(false));
        let (snaps_c, manifest_c, stop_c) = (
            Arc::clone(&snapshots),
            Arc::clone(&manifest),
            Arc::clone(&stop),
        );
        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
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
                        snaps_c.lock().unwrap().push(req);
                        WorkerMessage::SnapshotResponse(SnapshotResponse {
                            job_id: req.job_id,
                            epoch: req.epoch,
                            status: SnapshotStatus::Committed,
                            manifest: BlobId::new(
                                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                                *manifest_c.lock().unwrap(),
                            ),
                            captured_parts: SnapshotParts::FS_AND_MEMORY,
                            dirty_bytes: 0,
                            message: String::new(),
                            vivid_cpu_tag: None,
                            vivid_machine_view_digest: [0; 32],
                        })
                    }
                    other => panic!("unexpected worker message: {other:?}"),
                };
                let encoded = reply
                    .encode_frame(hdr.correlation_id)
                    .expect("encode reply");
                let _ = stream.write_all(&encoded);
            }
        });
        Self {
            addr,
            snapshots,
            manifest,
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

fn build_tenants() -> TenantRegistry {
    let reg = TenantRegistry::new();
    for (id, name, key) in [(TENANT_A, "tenant-a", KEY_A), (TENANT_B, "tenant-b", KEY_B)] {
        let mut t = TenantRecord::new(id, name.to_owned(), TenantQuotaMode::HomeShard);
        t.on_demand = TierQuota::unlimited();
        t.spot = TierQuota::unlimited();
        reg.create_tenant(t).unwrap();
        reg.register_api_key(id, "primary", key).unwrap();
    }
    reg
}

fn make_log_and_worker(manifest: [u8; 32]) -> (SharedShardLog, LogServer, MockWorker) {
    let worker = MockWorker::start(manifest);
    let log = SharedShardLog::new(ShardLog::in_memory_with_version(
        0,
        TERM,
        CURRENT_SHARD_SM_VERSION,
    ));
    log.register_worker(WorkerSummary {
        worker_id: WORKER_ID,
        identity: "worker-42".into(),
        spiffe_uri: String::new(),
        listen_addr: worker.addr.to_string(),
        tunnel_addr: String::new(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(7),
        total_cpu_millis: 8000,
        free_cpu_millis: 8000,
        total_memory_mib: 16384,
        free_memory_mib: 16384,
        reclaimable: false,
        draining: false,
        active_jobs: 0,
    });
    let log_server = LogServer::bind("127.0.0.1:0", log.clone()).unwrap();
    (log, log_server, worker)
}

fn place_job(log: &SharedShardLog, job_id: JobId, epoch: u64) {
    log.append_placement(
        TERM,
        PlacementRecord::assigned(
            job_id,
            WORKER_ID,
            Attempt(u32::try_from(epoch).unwrap()),
            PlacementEpoch(epoch),
            0,
            0,
            1_000,
        ),
    )
    .expect("append placement");
}

#[test]
fn binary_version_header_healthz_and_version_endpoint() {
    let (_log, log_server, _worker) = make_log_and_worker([0x11; 32]);
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::RemoteLog(log_server.local_addr()),
        )
        .with_api_key(Some(ADMIN_KEY.into())),
    )
    .expect("start api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();

    // Public /healthz returns "ok\n" (text) or {"status":"ok"} (JSON) without leaking binary version.
    let resp = send_http(addr, "GET", "/healthz", &[], "");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, "ok\n");
    assert_eq!(resp.headers.get("x-rvisor-binary-version"), None);

    let resp = send_http(
        addr,
        "GET",
        "/healthz",
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(resp.status, 200);
    assert_eq!(resp.headers.get("x-rvisor-binary-version"), None);
    assert_eq!(json_str_field(&resp.body, "status"), Some("ok"));
    assert_eq!(json_u64_field(&resp.body, "binary_version"), None);

    // Public /v1/version is removed (404); version lives on the internal listener.
    let pub_ver = send_http(
        addr,
        "GET",
        "/v1/version",
        &[("Authorization", &format!("Bearer {ADMIN_KEY}"))],
        "",
    );
    assert_eq!(pub_ver.status, 404, "body={}", pub_ver.body);

    // Unauthenticated GET /internal/v1/version (JSON) on the internal listener.
    let resp = send_http(
        int_addr,
        "GET",
        "/internal/v1/version",
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(resp.status, 200);
    assert_eq!(
        resp.headers
            .get("x-rvisor-binary-version")
            .map(String::as_str),
        Some(BINARY_VERSION_TAG)
    );
    assert_eq!(
        json_u64_field(&resp.body, "binary_version"),
        Some(BINARY_VERSION)
    );
    assert_eq!(
        json_str_field(&resp.body, "binary_version_tag"),
        Some(BINARY_VERSION_TAG)
    );
    assert_eq!(
        json_u64_field(&resp.body, "protocol_version"),
        Some(u64::from(PROTOCOL_VERSION))
    );
    assert_eq!(
        json_u64_field(&resp.body, "record_version"),
        Some(u64::from(RECORD_VERSION))
    );

    // Unauthenticated GET /internal/v1/version (plain text) and HEAD /internal/v1/version.
    let resp = send_http(int_addr, "GET", "/internal/v1/version", &[], "");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, format!("{BINARY_VERSION_TAG}\n"));

    let resp = send_http(int_addr, "HEAD", "/internal/v1/version", &[], "");
    assert_eq!(resp.status, 200);
    assert!(resp.body.is_empty());
    assert_eq!(
        resp.headers
            .get("x-rvisor-binary-version")
            .map(String::as_str),
        Some(BINARY_VERSION_TAG)
    );

    // POST /internal/v1/version -> 405 Method Not Allowed (still carries version header).
    let resp = send_http(int_addr, "POST", "/internal/v1/version", &[], "");
    assert_eq!(resp.status, 405);
    assert_eq!(
        resp.headers
            .get("x-rvisor-binary-version")
            .map(String::as_str),
        Some(BINARY_VERSION_TAG)
    );

    // Authenticated public /v1/sandboxes succeeds without emitting X-Rvisor-Binary-Version.
    let auth_hdr = format!("Bearer {ADMIN_KEY}");
    let resp = send_http(
        addr,
        "GET",
        "/v1/sandboxes",
        &[("Authorization", &auth_hdr), ("Accept", "application/json")],
        "",
    );
    assert_eq!(resp.status, 200);
    assert_eq!(resp.headers.get("x-rvisor-binary-version"), None);
}

#[test]
fn attach_ticket_endpoint_validation_isolation_and_verification() {
    let (log, log_server, worker) = make_log_and_worker([0x22; 32]);

    // 1. Server without attach_ticket_issuer returns 501.
    let unconfigured = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::RemoteLog(log_server.local_addr()),
        )
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_tenants(build_tenants()),
    )
    .expect("start unconfigured api");
    let auth_a = format!("Bearer {KEY_A}");
    let auth_b = format!("Bearer {KEY_B}");

    let resp = send_http(
        unconfigured.local_addr(),
        "POST",
        "/v1/sandboxes/job-0000000000000001/attach-ticket",
        &[("Authorization", &auth_a), ("Accept", "application/json")],
        "",
    );
    assert_eq!(resp.status, 501, "{}", resp.body);
    assert_eq!(
        json_str_field(&resp.body, "error"),
        Some("attach_tickets_disabled")
    );
    drop(unconfigured);

    // 2. Server with AttachTicketIssuer (worker target).
    let keypair = AttachTicketKeyPair::generate(7).expect("generate keypair");
    let verifier = AttachTicketVerifier::new([keypair.public_key()]);
    let issuer = Arc::new(AttachTicketIssuer::new(keypair));

    let api_worker = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::RemoteLog(log_server.local_addr()),
        )
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_tenants(build_tenants())
        .with_attach_ticket_issuer(Arc::clone(&issuer))
        .with_attach_ticket_ttl_ms(30_000),
    )
    .expect("start api_worker");
    let addr = api_worker.local_addr();

    // GET -> 405 Method Not Allowed.
    let resp = send_http(
        addr,
        "GET",
        "/v1/sandboxes/job-0000000000000001/attach-ticket",
        &[("Authorization", &auth_a), ("Accept", "application/json")],
        "",
    );
    assert_eq!(resp.status, 405, "{}", resp.body);

    // Unknown sandbox -> 404.
    let resp = send_http(
        addr,
        "POST",
        "/v1/sandboxes/job-00000000000000z7/attach-ticket",
        &[("Authorization", &auth_a), ("Accept", "application/json")],
        "",
    );
    assert_eq!(resp.status, 404, "{}", resp.body);

    // Create a sandbox as tenant A (still Pending -> 409 not_running).
    let create_resp = send_http(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
            ("Idempotency-Key", "00000000000000000000000000000001"),
        ],
        "{}",
    );
    assert_eq!(create_resp.status, 201, "{}", create_resp.body);
    let job_id = job_id_of(&create_resp.body);
    let ticket_path = format!("/v1/sandboxes/{}/attach-ticket", job_id);

    let resp = send_http(
        addr,
        "POST",
        &ticket_path,
        &[("Authorization", &auth_a), ("Accept", "application/json")],
        "",
    );
    assert_eq!(resp.status, 409, "{}", resp.body);
    assert_eq!(json_str_field(&resp.body, "error"), Some("not_running"));

    // Place the sandbox on worker.
    place_job(&log, job_id, 3);

    // Tenant B cannot request a ticket for tenant A's sandbox -> 404.
    let resp = send_http(
        addr,
        "POST",
        &ticket_path,
        &[("Authorization", &auth_b), ("Accept", "application/json")],
        "",
    );
    assert_eq!(resp.status, 404, "{}", resp.body);

    // Invalid kind -> 400.
    let resp = send_http(
        addr,
        "POST",
        &ticket_path,
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        r#"{"kind":"bogus"}"#,
    );
    assert_eq!(resp.status, 400, "{}", resp.body);

    // Empty body defaults to Pty, worker target.
    let resp = send_http(
        addr,
        "POST",
        &ticket_path,
        &[("Authorization", &auth_a)],
        "",
    );
    assert_eq!(resp.status, 200, "{}", resp.body);
    let token = json_str_field(&resp.body, "ticket").expect("ticket");
    let target_addr = json_str_field(&resp.body, "target_addr").expect("target_addr");
    let target_kind = json_str_field(&resp.body, "target_kind").expect("target_kind");
    let session_id_hex = json_str_field(&resp.body, "session_id").expect("session_id");
    let expires_at = json_u64_field(&resp.body, "expires_at_unix_ms").expect("expires_at");
    let fallback_url =
        json_str_field(&resp.body, "fallback_attach_url").expect("fallback_attach_url");

    assert_eq!(target_addr, worker.addr.to_string());
    assert_eq!(target_kind, "worker");
    assert_eq!(session_id_hex.len(), 32);
    assert_eq!(fallback_url, format!("/v1/sandboxes/{}/attach", job_id));

    let claims = verifier
        .verify(
            token,
            &AttachTicketVerifyOptions::at(now_unix_ms())
                .with_job_id(job_id)
                .with_epoch(PlacementEpoch(3))
                .with_target_addr(worker.addr.to_string())
                .with_kind(AttachTicketKind::Pty),
        )
        .expect("verify pty ticket");
    assert_eq!(claims.tenant_id, TENANT_A);
    assert_eq!(format!("{:032x}", claims.session_id), session_id_hex);
    assert_eq!(claims.exp_unix_ms, expires_at);

    // Explicit kind="exec", offset, kill_on_close, with edge address configured.
    let edge_addr = "edge.rvisor.internal:7443";
    let api_edge = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::RemoteLog(log_server.local_addr()),
        )
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_tenants(build_tenants())
        .with_attach_ticket_issuer(Arc::clone(&issuer))
        .with_attach_ticket_edge_addr(Some(edge_addr.to_owned())),
    )
    .expect("start api_edge");

    let resp = send_http(
        api_edge.local_addr(),
        "POST",
        &ticket_path,
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        r#"{"kind":"exec","offset":128,"kill_on_close":true}"#,
    );
    assert_eq!(resp.status, 200, "{}", resp.body);
    let token = json_str_field(&resp.body, "ticket").expect("ticket");
    assert_eq!(json_str_field(&resp.body, "target_addr"), Some(edge_addr));
    assert_eq!(json_str_field(&resp.body, "target_kind"), Some("edge"));
    let claims = verifier
        .verify(
            token,
            &AttachTicketVerifyOptions::at(now_unix_ms())
                .with_job_id(job_id)
                .with_epoch(PlacementEpoch(3))
                .with_target_addr(edge_addr)
                .with_kind(AttachTicketKind::Exec),
        )
        .expect("verify exec edge ticket");
    assert_eq!(claims.tenant_id, TENANT_A);

    // Exit the sandbox -> 409 not_running.
    log.append_exit(
        TERM,
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Exited,
            worker_id: WORKER_ID,
            epoch: PlacementEpoch(3),
            attempt: Attempt(3),
            exit_code: 0,
            exited_at_unix_ms: now_unix_ms(),
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .expect("append exit");
    let resp = send_http(
        addr,
        "POST",
        &ticket_path,
        &[("Authorization", &auth_a), ("Accept", "application/json")],
        "",
    );
    assert_eq!(resp.status, 409, "{}", resp.body);
    assert_eq!(json_str_field(&resp.body, "error"), Some("not_running"));
}

#[test]
fn issue_402_stop_last_snapshot_idempotent_stop_default_resume_and_delete_snapshot() {
    let manifest_a = [0xaa; 32];
    let (log, log_server, worker) = make_log_and_worker(manifest_a);
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::RemoteLog(log_server.local_addr()),
        )
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_tenants(build_tenants()),
    )
    .expect("start api");
    let addr = api.local_addr();
    let auth_a = format!("Bearer {KEY_A}");
    let auth_b = format!("Bearer {KEY_B}");

    // 1. Create and place a sandbox for tenant A.
    let create = send_http(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
            ("Idempotency-Key", "00000000000000000000000000000010"),
        ],
        "{}",
    );
    assert_eq!(create.status, 201, "{}", create.body);
    let job_id = job_id_of(&create.body);
    let job_path = format!("/v1/sandboxes/{}", job_id);
    place_job(&log, job_id, 1);

    // Before stop, GET /v1/sandboxes/<id> omits last_snapshot_id.
    let get_before = send_http(
        addr,
        "GET",
        &job_path,
        &[("Authorization", &auth_a), ("Accept", "application/json")],
        "",
    );
    assert_eq!(get_before.status, 200, "{}", get_before.body);
    assert_eq!(json_str_field(&get_before.body, "last_snapshot_id"), None);

    // 2. Stop the sandbox -> records manifest_a and returns opaque snapshot_id.
    let stop_resp = send_http(
        addr,
        "POST",
        &format!("{job_path}/snapshot"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(stop_resp.status, 200, "{}", stop_resp.body);
    let snap_a = json_str_field(&stop_resp.body, "snapshot_id")
        .expect("snapshot_id in stop response")
        .to_owned();
    assert!(snap_a.starts_with("snap-"), "snap_a={snap_a}");
    assert_eq!(json_str_field(&stop_resp.body, "manifest_digest"), None);
    assert_eq!(worker.snapshots.lock().unwrap().len(), 1);

    // 3. GET /v1/sandboxes/<id> now surfaces last_snapshot_id.
    let get_stopped = send_http(
        addr,
        "GET",
        &job_path,
        &[("Authorization", &auth_a), ("Accept", "application/json")],
        "",
    );
    assert_eq!(get_stopped.status, 200, "{}", get_stopped.body);
    assert_eq!(json_str_field(&get_stopped.body, "state"), Some("stopped"));
    assert_eq!(
        json_str_field(&get_stopped.body, "last_snapshot_id"),
        Some(snap_a.as_str())
    );

    // 4. Idempotent retry of stop returns 200 with same snapshot_id and does NOT hit worker.
    let stop_retry = send_http(
        addr,
        "POST",
        &format!("{job_path}/snapshot"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(stop_retry.status, 200, "{}", stop_retry.body);
    assert_eq!(
        json_str_field(&stop_retry.body, "snapshot_id"),
        Some(snap_a.as_str())
    );
    assert_eq!(worker.snapshots.lock().unwrap().len(), 1);

    // 5. Resume omitting snapshot_id defaults to last_snapshot_id.
    let resume_resp = send_http(
        addr,
        "POST",
        &format!("{job_path}/resume"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
            ("Idempotency-Key", "00000000000000000000000000000011"),
        ],
        "{}",
    );
    assert_eq!(resume_resp.status, 201, "{}", resume_resp.body);
    let q = log.query_job(job_id);
    assert_eq!(q.create_request.unwrap().manifest_digest, manifest_a);

    // Stop the resumed sandbox again with a new manifest so we can test DELETE /v1/snapshots.
    let manifest_b = [0xbb; 32];
    *worker.manifest.lock().unwrap() = manifest_b;
    place_job(&log, job_id, 2);
    let stop_resp2 = send_http(
        addr,
        "POST",
        &format!("{job_path}/snapshot"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(stop_resp2.status, 200, "{}", stop_resp2.body);
    let snap_b = json_str_field(&stop_resp2.body, "snapshot_id")
        .expect("snapshot_id in stop2 response")
        .to_owned();
    assert!(snap_b.starts_with("snap-"), "snap_b={snap_b}");
    assert_ne!(snap_b, snap_a);
    assert!(log.manifest_owned(TENANT_A, &manifest_b));

    // 6. DELETE /v1/snapshots/<snap_id>: method, validation, tenant isolation, and removal.
    let bad_method = send_http(
        addr,
        "GET",
        &format!("/v1/snapshots/{snap_b}"),
        &[("Authorization", &auth_a), ("Accept", "application/json")],
        "",
    );
    assert_eq!(bad_method.status, 405, "{}", bad_method.body);

    let bad_digest = send_http(
        addr,
        "DELETE",
        "/v1/snapshots/snap-not-a-valid-id",
        &[("Authorization", &auth_a), ("Accept", "application/json")],
        "",
    );
    assert_eq!(bad_digest.status, 400, "{}", bad_digest.body);
    assert_eq!(
        json_str_field(&bad_digest.body, "error"),
        Some("invalid_snapshot_id")
    );

    let missing_named = send_http(
        addr,
        "DELETE",
        "/v1/snapshots/not-a-digest",
        &[("Authorization", &auth_a), ("Accept", "application/json")],
        "",
    );
    assert_eq!(missing_named.status, 404, "{}", missing_named.body);
    assert_eq!(
        json_str_field(&missing_named.body, "error"),
        Some("named_snapshot_not_found")
    );

    // Other tenant gets 404.
    let foreign_del = send_http(
        addr,
        "DELETE",
        &format!("/v1/snapshots/{snap_b}"),
        &[("Authorization", &auth_b), ("Accept", "application/json")],
        "",
    );
    assert_eq!(foreign_del.status, 404, "{}", foreign_del.body);
    assert_eq!(
        json_str_field(&foreign_del.body, "error"),
        Some("snapshot_not_found")
    );
    assert!(log.manifest_owned(TENANT_A, &manifest_b));

    // Owner deletes snapshot -> 200 {"deleted":true,"id":"<snap_b>"}.
    let del_ok = send_http(
        addr,
        "DELETE",
        &format!("/v1/snapshots/{snap_b}"),
        &[("Authorization", &auth_a), ("Accept", "application/json")],
        "",
    );
    assert_eq!(del_ok.status, 200, "{}", del_ok.body);
    assert!(del_ok.body.contains(r#""deleted":true"#), "{}", del_ok.body);
    assert_eq!(json_str_field(&del_ok.body, "id"), Some(snap_b.as_str()));
    assert!(!log.manifest_owned(TENANT_A, &manifest_b));
    assert!(
        !log.live_job_roots()
            .iter()
            .any(|r| r.manifest_blob.is_some_and(|b| b.digest == manifest_b))
    );

    // Second delete -> 404.
    let del_again = send_http(
        addr,
        "DELETE",
        &format!("/v1/snapshots/{snap_b}"),
        &[("Authorization", &auth_a), ("Accept", "application/json")],
        "",
    );
    assert_eq!(del_again.status, 404, "{}", del_again.body);
    assert_eq!(
        json_str_field(&del_again.body, "error"),
        Some("snapshot_not_found")
    );

    // GET /v1/sandboxes/<id> no longer shows last_snapshot_id.
    let get_after_del = send_http(
        addr,
        "GET",
        &job_path,
        &[("Authorization", &auth_a), ("Accept", "application/json")],
        "",
    );
    assert_eq!(get_after_del.status, 200, "{}", get_after_del.body);
    assert_eq!(
        json_str_field(&get_after_del.body, "last_snapshot_id"),
        None
    );

    // Retrying stop when last_snapshot_id is None -> 409 not_running.
    let stop_after_del = send_http(
        addr,
        "POST",
        &format!("{job_path}/snapshot"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(stop_after_del.status, 409, "{}", stop_after_del.body);

    // Resuming without snapshot_id when last_snapshot_id is None -> 400.
    let resume_no_snap = send_http(
        addr,
        "POST",
        &format!("{job_path}/resume"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
            ("Idempotency-Key", "00000000000000000000000000000012"),
        ],
        "{}",
    );
    assert_eq!(resume_no_snap.status, 400, "{}", resume_no_snap.body);
}
