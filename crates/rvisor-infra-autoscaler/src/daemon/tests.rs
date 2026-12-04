//! Unit and in-process integration tests for the autoscaler daemon runtime.

use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_membership::{RegionState, RegionStatusRecord};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, MtlsTcpConnector,
    PeerPolicy, RotatingSvidStore, SvidId, SvidPemPaths, SvidRole, SvidRoleKind, TwoLoopAuthority,
    build_mtls_client_config, now_unix_secs, write_svid_pem_files,
};

use super::http_status::{MAX_HTTP_BODY_BYTES, MAX_HTTP_HEADER_BYTES, write_test_json_response};
use super::*;
use crate::http_util::read_http_request;
use crate::json::{JsonValue, parse_json};

static TEST_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-autoscaler-unit-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn send_http_with_auth(
    addr: SocketAddr,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: &str,
) -> (u16, String) {
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect http");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let auth_line = match auth {
        Some(h) => format!("Authorization: {h}\r\n"),
        None => String::new(),
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth_line}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, resp_body) = raw.split_once("\r\n\r\n").expect("http response separator");
    let code: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (code, resp_body.to_owned())
}

fn send_mtls_http(
    connector: &MtlsTcpConnector,
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: &str,
) -> Result<(u16, String), String> {
    let mut tls = connector
        .connect(addr, "localhost")
        .map_err(|e| e.to_string())?;
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    tls.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    tls.flush().map_err(|e| e.to_string())?;
    let mut raw = String::new();
    let _ = tls.read_to_string(&mut raw);
    let (head, resp_body) = raw
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("missing separator in `{raw}`"))?;
    let code: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("invalid status line in `{head}`"))?;
    Ok((code, resp_body.to_owned()))
}

struct StallingStatusApi {
    addr: SocketAddr,
    status_calls: Arc<AtomicUsize>,
    release_first: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl StallingStatusApi {
    fn start(pool_count: usize) -> (Self, mpsc::Receiver<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stalling api");
        let addr = listener.local_addr().unwrap();
        let status_calls = Arc::new(AtomicUsize::new(0));
        let release_first = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (first_status_tx, first_status_rx) = mpsc::channel();

        let mut entries = Vec::with_capacity(pool_count);
        for i in 0..pool_count {
            let qid = 5_000 + i as u64;
            entries.push(format!(
                r#"{{"name":"fn-{i}","tenant_id":1,"revision":1,"current":true,"spec_digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","queue_object_id":{qid},"shape_class":1,"cpu_millis":1000,"memory_mib":512,"tier":"spot","runtime":"rvisor","target_concurrency":1,"max_concurrency":2,"min_replicas":0,"max_replicas":4,"buffer_replicas":0,"scaleup_window_ms":0,"scaledown_window_ms":0,"stale_after_ms":30000,"created_at_unix_ms":1700000000000,"updated_at_unix_ms":1700000000000}}"#
            ));
        }
        let list_body = format!("{{\"functions\":[{}]}}", entries.join(","));

        let calls_c = Arc::clone(&status_calls);
        let release_c = Arc::clone(&release_first);
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_c.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                let Ok(req) =
                    read_http_request(&mut stream, MAX_HTTP_HEADER_BYTES, MAX_HTTP_BODY_BYTES)
                else {
                    continue;
                };
                if req.method == "GET" && req.path == "/v1/internal/functions" {
                    write_test_json_response(&mut stream, 200, "OK", &list_body);
                } else if req.method == "GET" && req.path.ends_with("/status") {
                    let prev = calls_c.fetch_add(1, Ordering::AcqRel);
                    if prev == 0 {
                        let _ = first_status_tx.send(());
                    }
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(25)));
                    let mut scratch = [0u8; 64];
                    while !stop_c.load(Ordering::Acquire)
                        && !(prev == 0 && release_c.load(Ordering::Acquire))
                    {
                        match stream.read(&mut scratch) {
                            Ok(0) => break,
                            Ok(_) => {}
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                                ) => {}
                            Err(_) => break,
                        }
                    }
                } else {
                    write_test_json_response(
                        &mut stream,
                        404,
                        "Not Found",
                        r#"{"error":"not_found"}"#,
                    );
                }
            }
        });

        (
            Self {
                addr,
                status_calls,
                release_first,
                stop,
                handle: Some(handle),
            },
            first_status_rx,
        )
    }

    fn status_calls(&self) -> usize {
        self.status_calls.load(Ordering::Acquire)
    }

    fn release_first_status(&self) {
        self.release_first.store(true, Ordering::Release);
    }
}

impl Drop for StallingStatusApi {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn daemon_shutdown_aborts_function_round_before_remaining_pools() {
    let pool_count = 10;
    let per_call_timeout = Duration::from_secs(2);
    let shutdown_bound = per_call_timeout;

    let (api, first_status_rx) = StallingStatusApi::start(pool_count);
    let cfg = AutoscalerCliConfig {
        driver: DriverKind::Static,
        tick_interval_ms: 25,
        reconcile_interval_ms: 100,
        api_addr: Some(api.addr),
        data_addr: Some("127.0.0.1:1".to_owned()),
        function_interval_ms: 25,
        ..AutoscalerCliConfig::default()
    };

    let stop = Arc::new(AtomicBool::new(false));
    let handle = AutoscalerDaemonHandle::start_inner(cfg, stop, Some(per_call_timeout))
        .expect("start daemon with short function API timeout");

    first_status_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("function loop did not issue initial status request");

    let shutdown_started = Instant::now();
    handle.shutdown();
    api.release_first_status();
    let _ = handle.join().expect("daemon join");
    let elapsed = shutdown_started.elapsed();

    assert!(
        elapsed < shutdown_bound,
        "shutdown took {elapsed:?}, expected < {shutdown_bound:?}"
    );
    assert_eq!(
        api.status_calls(),
        1,
        "expected no further pool status calls after shutdown"
    );
}

#[test]
fn fail_closed_by_default_and_bearer_token_enforcement() {
    // 1. Default config (no mTLS, no token files, no --allow-insecure-local-http):
    //    POST /v1/shutdown and POST /v1/notices* MUST fail closed with 403 Forbidden.
    let cfg = AutoscalerCliConfig {
        driver: DriverKind::Sim,
        status_listen: Some("127.0.0.1:0".parse().unwrap()),
        spot_notice_listen: Some("127.0.0.1:0".parse().unwrap()),
        tick_interval_ms: 25,
        reconcile_interval_ms: 100,
        ..AutoscalerCliConfig::default()
    };
    assert_eq!(cfg.control_auth_mode(), ControlAuthMode::FailClosed);
    assert_eq!(cfg.notice_auth_mode(), ControlAuthMode::FailClosed);

    let handle = AutoscalerDaemonHandle::start(cfg).expect("start fail-closed daemon");
    let status_addr = handle.status_addr().unwrap();
    let spot_addr = handle.spot_notice_addr().unwrap();

    let (code, _) = send_http_with_auth(status_addr, "GET", "/healthz", None, "");
    assert_eq!(code, 200);
    let (code, body) = send_http_with_auth(status_addr, "POST", "/v1/shutdown", None, "");
    assert_eq!(
        code, 403,
        "unauthenticated shutdown must fail closed: {body}"
    );
    let (code, body) = send_http_with_auth(
        spot_addr,
        "POST",
        "/v1/notices/gcp",
        None,
        r#"{"preempted":true}"#,
    );
    assert_eq!(
        code, 403,
        "unauthenticated notices must fail closed: {body}"
    );
    handle.shutdown();
    let _ = handle.join().unwrap();

    // 2. Bearer token files configured: missing/wrong token -> 401, valid token -> 200/202.
    let tmp = TempDir::new("bearer-auth");
    let ctrl_tok = tmp.path.join("ctrl.token");
    let notice_tok = tmp.path.join("notice.token");
    fs::write(&ctrl_tok, "super-secret-control-token\n").unwrap();
    fs::write(&notice_tok, "super-secret-notice-token\n").unwrap();

    let cfg = AutoscalerCliConfig {
        driver: DriverKind::Sim,
        status_listen: Some("127.0.0.1:0".parse().unwrap()),
        spot_notice_listen: Some("127.0.0.1:0".parse().unwrap()),
        control_token_file: Some(ctrl_tok),
        notice_token_file: Some(notice_tok),
        tick_interval_ms: 25,
        reconcile_interval_ms: 100,
        ..AutoscalerCliConfig::default()
    };
    assert_eq!(cfg.control_auth_mode(), ControlAuthMode::BearerToken);
    assert_eq!(cfg.notice_auth_mode(), ControlAuthMode::BearerToken);

    let handle = AutoscalerDaemonHandle::start(cfg).expect("start bearer-auth daemon");
    let status_addr = handle.status_addr().unwrap();
    let spot_addr = handle.spot_notice_addr().unwrap();

    // /healthz remains readable; /status and /v1/shutdown enforce Bearer token.
    assert_eq!(
        send_http_with_auth(status_addr, "GET", "/healthz", None, "").0,
        200
    );
    assert_eq!(
        send_http_with_auth(status_addr, "GET", "/status", None, "").0,
        401
    );
    assert_eq!(
        send_http_with_auth(status_addr, "GET", "/status", Some("Bearer wrong"), "").0,
        401
    );
    assert_eq!(
        send_http_with_auth(
            status_addr,
            "GET",
            "/status",
            Some("Bearer super-secret-control-token"),
            "",
        )
        .0,
        200
    );

    assert_eq!(
        send_http_with_auth(
            spot_addr,
            "POST",
            "/v1/notices/gcp",
            None,
            r#"{"preempted":true}"#,
        )
        .0,
        401
    );
    assert_eq!(
        send_http_with_auth(
            spot_addr,
            "POST",
            "/v1/notices/gcp",
            Some("Bearer wrong"),
            r#"{"preempted":true}"#,
        )
        .0,
        401
    );
    assert_eq!(
        send_http_with_auth(
            spot_addr,
            "POST",
            "/v1/notices/gcp",
            Some("Bearer super-secret-notice-token"),
            r#"{"preempted":true,"instance_id":"gcp-1"}"#,
        )
        .0,
        202
    );

    assert_eq!(
        send_http_with_auth(
            status_addr,
            "POST",
            "/v1/shutdown",
            Some("Bearer wrong"),
            ""
        )
        .0,
        401
    );
    assert_eq!(
        send_http_with_auth(
            status_addr,
            "POST",
            "/v1/shutdown",
            Some("Bearer super-secret-control-token"),
            "",
        )
        .0,
        200
    );
    let snap = handle.join().unwrap();
    assert_eq!(snap.spot_notices_ingested, 1);
}

#[test]
fn mtls_listener_accepts_authorized_spiffe_peers_and_rejects_unauthorized_or_plaintext() {
    let tmp = TempDir::new("mtls");
    let now_s = now_unix_secs();
    let authority = TwoLoopAuthority::new(
        "cluster.local",
        now_s,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap svid authority");

    let autoscaler_id =
        SvidId::from_role("cluster.local", &SvidRole::autoscaler("us-east-1", "as-1")).unwrap();
    let autoscaler_leaf = authority
        .issue_leaf(&autoscaler_id, now_s, DEFAULT_LEAF_TTL_SECS)
        .unwrap();

    let pem_paths = SvidPemPaths {
        cert_chain: tmp.path.join("autoscaler.crt"),
        private_key: tmp.path.join("autoscaler.key"),
        trust_bundle: tmp.path.join("ca.crt"),
        trust_domain: "cluster.local".to_owned(),
    };
    let trust_store = authority.trust_bundle_store();
    write_svid_pem_files(&pem_paths, &autoscaler_leaf, &trust_store.current()).unwrap();

    let cfg = AutoscalerCliConfig {
        driver: DriverKind::Sim,
        region: "us-east-1".to_owned(),
        status_listen: Some("127.0.0.1:0".parse().unwrap()),
        spot_notice_listen: Some("127.0.0.1:0".parse().unwrap()),
        tls: Some(TlsCliConfig {
            cert_path: pem_paths.cert_chain,
            key_path: pem_paths.private_key,
            ca_path: pem_paths.trust_bundle,
            trust_domain: "cluster.local".to_owned(),
            region: "us-east-1".to_owned(),
            reload_interval_secs: 0,
        }),
        tick_interval_ms: 25,
        reconcile_interval_ms: 100,
        ..AutoscalerCliConfig::default()
    };
    assert_eq!(cfg.control_auth_mode(), ControlAuthMode::Mtls);

    let handle = AutoscalerDaemonHandle::start(cfg).expect("start mTLS daemon");
    let status_addr = handle.status_addr().unwrap();
    let spot_addr = handle.spot_notice_addr().unwrap();

    let server_policy =
        PeerPolicy::roles_in_region("cluster.local", "us-east-1", [SvidRoleKind::Autoscaler]);

    // 1. Plaintext client is rejected by mTLS listener.
    let mut plain = TcpStream::connect_timeout(&status_addr, Duration::from_secs(2)).unwrap();
    plain
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let _ = plain.write_all(b"GET /status HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let mut plain_buf = Vec::new();
    let _ = plain.read_to_end(&mut plain_buf);
    assert!(
        !String::from_utf8_lossy(&plain_buf).contains("HTTP/1.1 200"),
        "plaintext client must not get HTTP 200 from mTLS listener"
    );

    // 2. Unauthorized SPIFFE role (Edge) is rejected during mTLS handshake.
    let edge_id =
        SvidId::from_role("cluster.local", &SvidRole::edge("us-east-1", "edge-1")).unwrap();
    let edge_leaf = authority
        .issue_leaf(&edge_id, now_s, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let edge_cfg = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&edge_leaf).unwrap()),
        trust_store.clone(),
        server_policy.clone(),
    )
    .unwrap();
    let edge_conn = MtlsTcpConnector::new(edge_cfg).with_handshake_timeout(Duration::from_secs(2));
    assert!(
        send_mtls_http(&edge_conn, status_addr, "POST", "/v1/shutdown", "").is_err(),
        "unauthorized Edge SPIFFE peer must be rejected"
    );

    // 3. Authorized Worker SPIFFE peer can post spot notices over mTLS.
    let worker_id =
        SvidId::from_role("cluster.local", &SvidRole::worker("us-east-1", "w-1")).unwrap();
    let worker_leaf = authority
        .issue_leaf(&worker_id, now_s, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let worker_cfg = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap()),
        trust_store.clone(),
        server_policy.clone(),
    )
    .unwrap();
    let worker_conn =
        MtlsTcpConnector::new(worker_cfg).with_handshake_timeout(Duration::from_secs(2));
    let (code, body) = send_mtls_http(
        &worker_conn,
        spot_addr,
        "POST",
        "/v1/notices/gcp",
        r#"{"preempted":true,"instance_id":"w-1"}"#,
    )
    .expect("worker mTLS notice should succeed");
    assert_eq!(code, 202, "body={body}");

    // 4. Authorized Api SPIFFE peer can read /status and trigger POST /v1/shutdown over mTLS.
    let api_id = SvidId::from_role("cluster.local", &SvidRole::api("us-east-1", "api-1")).unwrap();
    let api_leaf = authority
        .issue_leaf(&api_id, now_s, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let api_cfg = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&api_leaf).unwrap()),
        trust_store,
        server_policy,
    )
    .unwrap();
    let api_conn = MtlsTcpConnector::new(api_cfg).with_handshake_timeout(Duration::from_secs(2));
    let (code, status_body) =
        send_mtls_http(&api_conn, status_addr, "GET", "/status", "").expect("api mTLS /status");
    assert_eq!(code, 200);
    let doc = parse_json(&status_body).unwrap();
    assert_eq!(
        doc.get("spot_notices_ingested").and_then(JsonValue::as_u64),
        Some(1)
    );

    let (code, _) =
        send_mtls_http(&api_conn, status_addr, "POST", "/v1/shutdown", "").expect("api shutdown");
    assert_eq!(code, 200);
    let _ = handle.join().unwrap();
}

#[test]
fn daemon_wires_region_blackout_and_rollout_controller_end_to_end() {
    let cfg = AutoscalerCliConfig {
        driver: DriverKind::Sim,
        region: "us-west-2".to_owned(),
        status_listen: Some("127.0.0.1:0".parse().unwrap()),
        spot_notice_listen: Some("127.0.0.1:0".parse().unwrap()),
        allow_insecure_local_http: true,
        spillover_regions: vec!["us-east-1".to_owned()],
        rollout_max_unavailable: Some(1),
        tick_interval_ms: 20,
        reconcile_interval_ms: 50,
        ..AutoscalerCliConfig::default()
    };

    let handle = AutoscalerDaemonHandle::start(cfg).expect("start daemon");
    let status_addr = handle.status_addr().unwrap();
    let spot_addr = handle.spot_notice_addr().unwrap();

    // 1. Trigger a regional blackout and verify GET /status exposes it.
    let blackout_rec = RegionStatusRecord {
        region_id: "us-west-2".to_owned(),
        state: RegionState::Blackout,
        epoch: 1,
        updated_at_unix_ms: 1_700_000_000_000,
        reason: "az-wide-network-partition".to_owned(),
    };
    assert!(handle.apply_region_status(&blackout_rec).is_applied());

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_blackout = false;
    while Instant::now() < deadline {
        let (code, body) = send_http_with_auth(status_addr, "GET", "/status", None, "");
        assert_eq!(code, 200);
        let doc = parse_json(&body).unwrap();
        if doc
            .get("region_blackout")
            .and_then(|rb| rb.get("blackout_active"))
            .and_then(JsonValue::as_bool)
            == Some(true)
        {
            assert_eq!(
                doc.get("region_blackout")
                    .and_then(|rb| rb.get_str("local_region_state")),
                Some("blackout")
            );
            assert_eq!(
                doc.get("region_blackout")
                    .and_then(|rb| rb.get("blackouts_entered"))
                    .and_then(JsonValue::as_u64),
                Some(1)
            );
            saw_blackout = true;
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        saw_blackout,
        "GET /status did not reflect active region blackout"
    );

    // 2. Start a rollout, send a spot interruption notice via webhook, and confirm spot churn
    //    is counted as ignored non-failure without halting the rollout.
    handle
        .start_rollout([1u8; 32], [2u8; 32], RolloutConfig::default())
        .expect("start rollout");
    let (code, _) = send_http_with_auth(
        spot_addr,
        "POST",
        "/v1/notices/gcp",
        None,
        r#"{"preempted":true,"instance_id":"spot-w-9"}"#,
    );
    assert_eq!(code, 202);

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_rollout_spot_ignored = false;
    while Instant::now() < deadline {
        let (code, body) = send_http_with_auth(status_addr, "GET", "/status", None, "");
        assert_eq!(code, 200);
        let doc = parse_json(&body).unwrap();
        if let Some(ro) = doc.get("rollout")
            && ro
                .get("spot_churn_events_ignored")
                .and_then(JsonValue::as_u64)
                == Some(1)
        {
            assert_eq!(ro.get("active").and_then(JsonValue::as_bool), Some(true));
            assert_eq!(ro.get_str("status"), Some("in_progress"));
            assert_eq!(ro.get("real_failures").and_then(JsonValue::as_u64), Some(0));
            saw_rollout_spot_ignored = true;
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        saw_rollout_spot_ignored,
        "GET /status did not reflect rollout controller ignoring spot churn"
    );

    handle.shutdown();
    let _ = handle.join().unwrap();
}

#[test]
fn server_http_parser_rejects_smuggling_and_oversized_headers() {
    use crate::http_util::{HttpParseError, read_http_request};

    // 1. Transfer-Encoding is rejected.
    let mut te_req =
        &b"POST /v1/shutdown HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n"[..];
    assert!(matches!(
        read_http_request(&mut te_req, 4096, 4096),
        Err(HttpParseError::BadRequest(
            "transfer-encoding not supported"
        ))
    ));

    // 2. Duplicate Content-Length is rejected.
    let mut dup_cl =
        &b"POST /v1/notices HTTP/1.1\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{}"[..];
    assert!(matches!(
        read_http_request(&mut dup_cl, 4096, 4096),
        Err(HttpParseError::BadRequest("duplicate content-length"))
    ));

    // 3. Leading '+' in Content-Length is rejected.
    let mut signed_cl = &b"POST /v1/notices HTTP/1.1\r\nContent-Length: +2\r\n\r\n{}"[..];
    assert!(matches!(
        read_http_request(&mut signed_cl, 4096, 4096),
        Err(HttpParseError::BadRequest("invalid content-length"))
    ));

    // 4. Duplicate Authorization header is rejected.
    let mut dup_auth = &b"POST /v1/shutdown HTTP/1.1\r\nAuthorization: Bearer a\r\nAuthorization: Bearer b\r\n\r\n"[..];
    assert!(matches!(
        read_http_request(&mut dup_auth, 4096, 4096),
        Err(HttpParseError::BadRequest("duplicate authorization header"))
    ));

    // 5. Header block exceeding max_header_bytes within the first read chunk is rejected.
    let big_hdr = format!("GET /status HTTP/1.1\r\nX-Pad: {}\r\n\r\n", "a".repeat(200));
    let mut big_slice = big_hdr.as_bytes();
    assert!(matches!(
        read_http_request(&mut big_slice, 64, 4096),
        Err(HttpParseError::BadRequest("headers too large"))
    ));
}

#[test]
fn mtls_startup_rejects_wrong_role_and_wrong_region_leaf_svid() {
    let tmp = TempDir::new("mtls-startup-validate");
    let now_s = now_unix_secs();
    let authority = TwoLoopAuthority::new(
        "cluster.local",
        now_s,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap svid authority");
    let trust_store = authority.trust_bundle_store();

    // 1. Wrong role (Worker instead of Autoscaler).
    let worker_id =
        SvidId::from_role("cluster.local", &SvidRole::worker("us-east-1", "w-1")).unwrap();
    let worker_leaf = authority
        .issue_leaf(&worker_id, now_s, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let wrong_role_paths = SvidPemPaths {
        cert_chain: tmp.path.join("worker.crt"),
        private_key: tmp.path.join("worker.key"),
        trust_bundle: tmp.path.join("ca.crt"),
        trust_domain: "cluster.local".to_owned(),
    };
    write_svid_pem_files(&wrong_role_paths, &worker_leaf, &trust_store.current()).unwrap();
    let wrong_role_cfg = TlsCliConfig {
        cert_path: wrong_role_paths.cert_chain,
        key_path: wrong_role_paths.private_key,
        ca_path: wrong_role_paths.trust_bundle,
        trust_domain: "cluster.local".to_owned(),
        region: "us-east-1".to_owned(),
        reload_interval_secs: 0,
    };
    let err = super::mtls::build_mtls_runtime(&wrong_role_cfg)
        .err()
        .expect("wrong-role leaf must fail startup");
    assert!(
        err.to_string().contains("expected Autoscaler"),
        "unexpected error: {err}"
    );

    // 2. Wrong region (eu-west-1 instead of us-east-1).
    let wrong_region_id =
        SvidId::from_role("cluster.local", &SvidRole::autoscaler("eu-west-1", "as-1")).unwrap();
    let wrong_region_leaf = authority
        .issue_leaf(&wrong_region_id, now_s, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let wrong_region_paths = SvidPemPaths {
        cert_chain: tmp.path.join("eu.crt"),
        private_key: tmp.path.join("eu.key"),
        trust_bundle: tmp.path.join("ca2.crt"),
        trust_domain: "cluster.local".to_owned(),
    };
    write_svid_pem_files(
        &wrong_region_paths,
        &wrong_region_leaf,
        &trust_store.current(),
    )
    .unwrap();
    let wrong_region_cfg = TlsCliConfig {
        cert_path: wrong_region_paths.cert_chain,
        key_path: wrong_region_paths.private_key,
        ca_path: wrong_region_paths.trust_bundle,
        trust_domain: "cluster.local".to_owned(),
        region: "us-east-1".to_owned(),
        reload_interval_secs: 0,
    };
    let err = super::mtls::build_mtls_runtime(&wrong_region_cfg)
        .err()
        .expect("wrong-region leaf must fail startup");
    assert!(
        err.to_string().contains("does not match --tls-region"),
        "unexpected error: {err}"
    );
}
