#![forbid(unsafe_code)]

//! Unit and black-box CLI tests for the production `rvisor-infra-autoscaler` daemon (Phase 3B.2).

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_infra_autoscaler::daemon::{
    AutoscalerCliConfig, AutoscalerDaemonHandle, CliAction, DriverKind, MAX_HTTP_BODY_BYTES,
    parse_args_from,
};
use rvisor_infra_autoscaler::json::{JsonValue, parse_json};
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataServer, DataServerHandle, DataService, DataServiceConfig,
    DurabilityMode, ListenEndpoint, LocalWalDataLog, ObjectKind, SystemClock as DataSystemClock,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-autoscaler-cli-{prefix}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn wait_with_timeout(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + timeout;
        let child = self.child.as_mut().expect("child already reaped");
        loop {
            if let Some(status) = child.try_wait().expect("try_wait child") {
                self.child = None;
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for autoscaler child to exit"
            );
            thread::sleep(Duration::from_millis(15));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_for_addr_file(path: &Path, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(raw) = fs::read_to_string(path) {
            let trimmed = raw.trim();
            if let Ok(addr) = trimmed.parse::<SocketAddr>() {
                return addr;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for addr file {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(15));
    }
}

fn send_http(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .expect("connect to daemon http server");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    let req = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );
    stream
        .write_all(req.as_bytes())
        .expect("write http request");
    stream.flush().expect("flush http request");

    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read http response");

    let (head, resp_body) = raw
        .split_once("\r\n\r\n")
        .expect("http response missing header separator");
    let status_line = head.lines().next().expect("missing status line");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("missing status code")
        .parse()
        .expect("parse status code");
    (status_code, resp_body.to_owned())
}

// ============================================================================
// Unit Tests: parse_args_from
// ============================================================================

#[test]
fn parse_args_help_and_version() {
    assert_eq!(parse_args_from(["-h"]).unwrap(), CliAction::Help);
    assert_eq!(parse_args_from(["--help"]).unwrap(), CliAction::Help);
    assert_eq!(parse_args_from(["help"]).unwrap(), CliAction::Help);
    assert_eq!(parse_args_from(["--version"]).unwrap(), CliAction::Version);
    assert_eq!(parse_args_from(["-V"]).unwrap(), CliAction::Version);
}

#[test]
fn parse_args_all_drivers_and_full_flags() {
    for (name, expected) in [
        ("static", DriverKind::Static),
        ("sim", DriverKind::Sim),
        ("simulated", DriverKind::Sim),
        ("aws-fleet", DriverKind::AwsFleet),
        ("gcp", DriverKind::Gcp),
        ("azure", DriverKind::Azure),
        ("burst", DriverKind::Burst),
    ] {
        let action = parse_args_from(["--driver", name]).expect("driver should parse");
        match action {
            CliAction::Run(cfg) => assert_eq!(cfg.driver, expected),
            other => panic!("expected Run, got {other:?}"),
        }
    }

    // Legacy `--driver aws` MUST fail loudly directing operators to `aws-fleet` or `sim`.
    let aws_err = parse_args_from(["--driver", "aws"]).expect_err("--driver aws must fail");
    let aws_msg = aws_err.to_string();
    assert!(
        aws_msg.contains("aws-fleet") && aws_msg.contains("sim"),
        "expected actionable error for --driver aws, got: {aws_msg}"
    );

    let action = parse_args_from([
        "--driver=sim",
        "--region",
        "us-west-2",
        "--listen",
        "127.0.0.1:0",
        "--addr-file",
        "/tmp/status.addr",
        "--spot-notice-listen=127.0.0.1:0",
        "--spot-notice-addr-file=/tmp/spot.addr",
        "--control-token-file=/tmp/ctrl.token",
        "--notice-token-file=/tmp/notice.token",
        "--tls-cert=/tmp/as.crt",
        "--tls-key=/tmp/as.key",
        "--tls-ca=/tmp/ca.crt",
        "--tls-trust-domain=cluster.local",
        "--tls-region=us-west-2",
        "--tls-reload-interval-secs=10",
        "--spillover-region=us-east-1,eu-west-1",
        "--rollout-max-unavailable=3",
        "--shadow",
        "--tick-interval-ms",
        "50",
        "--reconcile-interval-ms",
        "250",
        "--membership-addr",
        "127.0.0.1:9001,127.0.0.1:9002",
        "--membership-addr",
        "127.0.0.1:9003",
        "--api-addr",
        "127.0.0.1:8080",
        "--api-key-file",
        "/tmp/admin.key",
        "--data-addr",
        "127.0.0.1:7001",
        "--function-interval-ms",
        "200",
        "--max-ticks",
        "10",
    ])
    .expect("full flag set should parse");

    let CliAction::Run(cfg) = action else {
        panic!("expected CliAction::Run");
    };
    assert_eq!(cfg.driver, DriverKind::Sim);
    assert_eq!(cfg.region, "us-west-2");
    assert_eq!(cfg.status_listen, Some("127.0.0.1:0".parse().unwrap()));
    assert_eq!(cfg.addr_file, Some(PathBuf::from("/tmp/status.addr")));
    assert_eq!(cfg.spot_notice_listen, Some("127.0.0.1:0".parse().unwrap()));
    assert_eq!(
        cfg.spot_notice_addr_file,
        Some(PathBuf::from("/tmp/spot.addr"))
    );
    assert_eq!(
        cfg.control_token_file,
        Some(PathBuf::from("/tmp/ctrl.token"))
    );
    assert_eq!(
        cfg.notice_token_file,
        Some(PathBuf::from("/tmp/notice.token"))
    );
    let tls = cfg.tls.as_ref().expect("tls config parsed");
    assert_eq!(tls.trust_domain, "cluster.local");
    assert_eq!(tls.region, "us-west-2");
    assert_eq!(tls.reload_interval_secs, 10);
    assert_eq!(cfg.spillover_regions, vec!["us-east-1", "eu-west-1"]);
    assert_eq!(cfg.rollout_max_unavailable, Some(3));
    assert!(cfg.shadow);
    assert_eq!(cfg.tick_interval_ms, 50);
    assert_eq!(cfg.reconcile_interval_ms, 250);
    assert_eq!(cfg.membership_addrs.len(), 3);
    assert_eq!(cfg.api_addr, Some("127.0.0.1:8080".parse().unwrap()));
    assert_eq!(cfg.api_key_file, Some(PathBuf::from("/tmp/admin.key")));
    assert_eq!(cfg.data_addr.as_deref(), Some("127.0.0.1:7001"));
    assert_eq!(cfg.function_interval_ms, 200);
    assert_eq!(cfg.max_ticks, Some(10));

    let CliAction::Run(once_cfg) = parse_args_from(["--once"]).unwrap() else {
        panic!("expected CliAction::Run");
    };
    assert_eq!(once_cfg.max_ticks, Some(1));
    assert_eq!(once_cfg.function_interval_ms, 1_000);
}

#[test]
fn parse_args_rejects_invalid_inputs() {
    let invalid_cases: &[&[&str]] = &[
        &["--driver", "invalid-cloud"],
        &["--driver", "aws"],
        &["--tls-cert", "/tmp/only-cert.pem"],
        &["--tls-reload-interval-secs", "5"],
        &["--listen", "0.0.0.0:9090", "--allow-insecure-local-http"],
        &["--rollout-max-unavailable", "0"],
        &["--region", "   "],
        &["--tick-interval-ms", "0"],
        &["--tick-interval-ms", "not-a-num"],
        &["--reconcile-interval-ms", "0"],
        &["--function-interval-ms", "0"],
        &["--function-interval-ms", "bad"],
        &["--max-ticks", "0"],
        &["--status-listen", "not-an-addr"],
        &["--spot-notice-listen", "127.0.0.1:99999"],
        &["--addr-file", "/tmp/a.addr"],
        &["--spot-notice-addr-file", "/tmp/b.addr"],
        &["--membership-addr", "bad-addr"],
        &["--membership-addr", ","],
        &["--api-addr", "not-an-addr"],
        &["--api-addr", "127.0.0.1:8080"],
        &["--data-addr", "127.0.0.1:7001"],
        &["--api-key-file", "/tmp/admin.key"],
        &["--api-addr", "127.0.0.1:8080", "--data-addr", "   "],
        &["--unknown-flag"],
        &["--shadow=true"],
        &["--once=1"],
    ];

    for case in invalid_cases {
        assert!(
            parse_args_from(*case).is_err(),
            "expected parse_args_from({case:?}) to fail"
        );
    }
}

// ============================================================================
// Black-Box Binary Tests
// ============================================================================

#[test]
fn black_box_sim_shadow_status_spot_notices_and_shutdown() {
    let tmp = TempDirGuard::new("sim-shadow");
    let status_addr_file = tmp.path().join("status.addr");
    let spot_addr_file = tmp.path().join("spot.addr");

    let child = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-autoscaler"))
        .args([
            "--driver",
            "sim",
            "--region",
            "us-west-2",
            "--shadow",
            "--status-listen",
            "127.0.0.1:0",
            "--addr-file",
            status_addr_file.to_str().unwrap(),
            "--spot-notice-listen",
            "127.0.0.1:0",
            "--spot-notice-addr-file",
            spot_addr_file.to_str().unwrap(),
            "--allow-insecure-local-http",
            "--tick-interval-ms",
            "25",
            "--reconcile-interval-ms",
            "50",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor-infra-autoscaler binary");
    let mut guard = ChildGuard::new(child);

    let status_addr = wait_for_addr_file(&status_addr_file, Duration::from_secs(5));
    let spot_addr = wait_for_addr_file(&spot_addr_file, Duration::from_secs(5));

    // Wait until at least 1 tick and 1 reconcile run have completed.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut status_doc = None;
    while Instant::now() < deadline {
        let (code, body) = send_http(status_addr, "GET", "/status", "");
        assert_eq!(code, 200);
        let doc = parse_json(&body).expect("valid /status JSON");
        let ticks = doc.get("ticks").and_then(JsonValue::as_u64).unwrap_or(0);
        let reconciles = doc
            .get("reconcile_runs")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        if ticks >= 1 && reconciles >= 1 {
            status_doc = Some(doc);
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let doc = status_doc.expect("daemon did not complete initial tick/reconcile");
    assert_eq!(doc.get_str("driver"), Some("sim"));
    assert_eq!(doc.get_str("region"), Some("us-west-2"));
    assert_eq!(doc.get("shadow").and_then(JsonValue::as_bool), Some(true));
    assert!(
        doc.get("last_tick_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0)
            > 0
    );

    // GET /healthz
    let (code, health_body) = send_http(status_addr, "GET", "/healthz", "");
    assert_eq!(code, 200);
    let health_doc = parse_json(&health_body).expect("valid /healthz JSON");
    assert_eq!(health_doc.get_str("status"), Some("ok"));
    assert_eq!(health_doc.get_str("driver"), Some("sim"));
    assert_eq!(health_doc.get_str("region"), Some("us-west-2"));
    assert_eq!(
        health_doc.get("shadow").and_then(JsonValue::as_bool),
        Some(true)
    );

    // 404 / 405 checks on status server.
    let (code, _) = send_http(status_addr, "GET", "/does-not-exist", "");
    assert_eq!(code, 404);
    let (code, _) = send_http(status_addr, "POST", "/healthz", "");
    assert_eq!(code, 405);

    // POST /v1/notices/aws with a real AWS EC2 Spot Interruption EventBridge JSON payload.
    let aws_eventbridge = r#"{
        "version": "0",
        "id": "11112222-3333-4444-5555-666677778888",
        "detail-type": "EC2 Spot Instance Interruption Warning",
        "source": "aws.ec2",
        "time": "2026-05-01T12:00:00Z",
        "region": "us-west-2",
        "detail": {
            "instance-id": "i-0abc123def4567890",
            "instance-action": "terminate"
        }
    }"#;
    let (code, resp_body) = send_http(spot_addr, "POST", "/v1/notices/aws", aws_eventbridge);
    assert_eq!(code, 202, "expected 202 Accepted, got body={resp_body}");
    let resp_doc = parse_json(&resp_body).expect("valid 202 JSON");
    assert_eq!(
        resp_doc.get("accepted").and_then(JsonValue::as_u64),
        Some(1)
    );

    // Confirm /status reflects spot_notices_ingested >= 1.
    let (code, body) = send_http(status_addr, "GET", "/status", "");
    assert_eq!(code, 200);
    let doc = parse_json(&body).expect("valid /status JSON");
    assert_eq!(
        doc.get("spot_notices_ingested").and_then(JsonValue::as_u64),
        Some(1)
    );

    // POST /v1/notices/gcp with GCP preempted metadata JSON.
    let (code, resp_body) = send_http(
        spot_addr,
        "POST",
        "/v1/notices/gcp",
        r#"{"preempted": true, "instance_id": "gcp-spot-vm-1"}"#,
    );
    assert_eq!(code, 202);
    assert_eq!(
        parse_json(&resp_body)
            .unwrap()
            .get("accepted")
            .and_then(JsonValue::as_u64),
        Some(1)
    );

    // POST /v1/notices/azure with Azure Scheduled Events JSON.
    let azure_payload = r#"{
        "DocumentIncarnation": 1,
        "Events": [
            {
                "EventId": "evt-1",
                "EventType": "Preempt",
                "ResourceType": "VirtualMachine",
                "Resources": ["az-vm-01"],
                "EventStatus": "Scheduled",
                "NotBefore": "2026-05-01T12:05:00Z"
            }
        ]
    }"#;
    let (code, resp_body) = send_http(spot_addr, "POST", "/v1/notices/azure", azure_payload);
    assert_eq!(code, 202);
    assert_eq!(
        parse_json(&resp_body)
            .unwrap()
            .get("accepted")
            .and_then(JsonValue::as_u64),
        Some(1)
    );

    // POST /v1/notices/aws with invalid JSON -> 400 Bad Request.
    let (code, _) = send_http(spot_addr, "POST", "/v1/notices/aws", "{not-valid-json");
    assert_eq!(code, 400);

    // Oversized body (> 64 KiB) -> 413 Payload Too Large.
    let huge = "x".repeat(MAX_HTTP_BODY_BYTES + 16);
    let (code, _) = send_http(spot_addr, "POST", "/v1/notices", &huge);
    assert_eq!(code, 413);

    // Graceful shutdown via POST /v1/shutdown -> 200 OK and exit status 0.
    let (code, shutdown_body) = send_http(status_addr, "POST", "/v1/shutdown", "");
    assert_eq!(code, 200);
    assert_eq!(
        parse_json(&shutdown_body).unwrap().get_str("status"),
        Some("shutting_down")
    );

    let exit_status = guard.wait_with_timeout(Duration::from_secs(5));
    assert!(
        exit_status.success(),
        "expected exit 0 after /v1/shutdown, got {exit_status}"
    );
}

#[test]
fn black_box_max_ticks_and_once_exit_cleanly() {
    let output = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-autoscaler"))
        .args([
            "--max-ticks",
            "2",
            "--driver",
            "static",
            "--tick-interval-ms",
            "10",
            "--reconcile-interval-ms",
            "10",
        ])
        .output()
        .expect("run rvisor-infra-autoscaler --max-ticks 2");
    assert!(
        output.status.success(),
        "expected exit 0, stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let once_output = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-autoscaler"))
        .args(["--driver", "static", "--once"])
        .output()
        .expect("run rvisor-infra-autoscaler --once");
    assert!(
        once_output.status.success(),
        "expected exit 0 for --once, stderr={}",
        String::from_utf8_lossy(&once_output.stderr)
    );
}

#[test]
fn black_box_aws_driver_fails_loudly_and_version_emits_tag() {
    let output = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-autoscaler"))
        .args(["--driver", "aws", "--once"])
        .output()
        .expect("run autoscaler --driver aws");
    assert!(!output.status.success(), "--driver aws must exit non-zero");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("aws-fleet") && stderr.contains("sim"),
        "expected actionable stderr for --driver aws, got: {stderr}"
    );

    let ver = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-autoscaler"))
        .arg("--version")
        .output()
        .expect("run autoscaler --version");
    assert!(ver.status.success());
    let stdout = String::from_utf8_lossy(&ver.stdout);
    assert_eq!(
        stdout.trim(),
        format!(
            "rvisor-infra-autoscaler {}",
            rvisor_protocol::BINARY_VERSION_TAG
        )
    );
}

#[test]
fn black_box_multicloud_drivers_fail_closed_on_missing_config() {
    for driver in ["aws-fleet", "gcp", "azure", "burst"] {
        let output = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-autoscaler"))
            .env_clear()
            .args(["--driver", driver, "--once"])
            .output()
            .expect("spawn autoscaler with cleared env");
        assert!(
            !output.status.success(),
            "driver `{driver}` should fail closed when required env config is missing"
        );
    }
}

#[test]
fn in_process_daemon_handle_tolerates_unreachable_membership_and_shuts_down() {
    let cfg = AutoscalerCliConfig {
        driver: DriverKind::Sim,
        region: "eu-west-1".to_owned(),
        status_listen: Some("127.0.0.1:0".parse().unwrap()),
        addr_file: None,
        spot_notice_listen: Some("127.0.0.1:0".parse().unwrap()),
        spot_notice_addr_file: None,
        shadow: true,
        tick_interval_ms: 20,
        reconcile_interval_ms: 40,
        // Port 1 on loopback is guaranteed unreachable (or refused), verifying no panic.
        membership_addrs: vec!["127.0.0.1:1".parse().unwrap()],
        max_ticks: Some(2),
        ..AutoscalerCliConfig::default()
    };

    let handle = AutoscalerDaemonHandle::start(cfg).expect("start daemon handle");
    assert!(handle.status_addr().is_some());
    assert!(handle.spot_notice_addr().is_some());

    let final_snap = handle.join().expect("join daemon handle");
    assert_eq!(final_snap.driver, "sim");
    assert_eq!(final_snap.region, "eu-west-1");
    assert!(final_snap.shadow);
    assert_eq!(final_snap.ticks, 2);
    assert!(final_snap.reconcile_runs >= 1);
    assert!(final_snap.function_pools.is_none());
    assert!(!final_snap.to_status_json().contains("function_pools"));
}

struct StubFunctionApi {
    addr: SocketAddr,
    scale_posts: Arc<Mutex<Vec<String>>>,
    seen_auth: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl StubFunctionApi {
    fn start(queue_id: u64, expected_key: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub api");
        let addr = listener.local_addr().unwrap();
        let scale_posts = Arc::new(Mutex::new(Vec::new()));
        let seen_auth = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let desired_state = Arc::new(AtomicU64::new(0));

        let posts_c = Arc::clone(&scale_posts);
        let auth_c = Arc::clone(&seen_auth);
        let stop_c = Arc::clone(&stop);
        let desired_c = Arc::clone(&desired_state);

        let handle = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_c.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 2048];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if header_end.is_none()
                                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                header_end = Some(pos);
                                let hdr_str = String::from_utf8_lossy(&buf[..pos]);
                                for line in hdr_str.lines().skip(1) {
                                    if let Some((k, v)) = line.split_once(':')
                                        && k.trim().eq_ignore_ascii_case("content-length")
                                    {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                            if let Some(pos) = header_end
                                && buf.len() >= pos + 4 + content_len
                            {
                                break;
                            }
                        }
                    }
                }
                let Some(pos) = header_end else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buf[..pos]).into_owned();
                let body =
                    String::from_utf8_lossy(&buf[pos + 4..pos + 4 + content_len]).into_owned();
                let req_line = head.lines().next().unwrap_or("");
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("");
                for line in head.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("authorization")
                    {
                        auth_c.lock().unwrap().push(v.trim().to_owned());
                    }
                }
                let expected_hdr = format!("Bearer {expected_key}");
                let authorized = head.lines().skip(1).any(|l| {
                    l.split_once(':').is_some_and(|(k, v)| {
                        k.trim().eq_ignore_ascii_case("authorization") && v.trim() == expected_hdr
                    })
                });
                let (status, reason, resp_body) = if !authorized {
                    (
                        401,
                        "Unauthorized",
                        r#"{"error":"unauthorized"}"#.to_owned(),
                    )
                } else if method == "GET" && target == "/v1/internal/functions" {
                    (
                        200,
                        "OK",
                        format!(
                            r#"{{"functions":[{{"name":"infer","tenant_id":1,"revision":1,"current":true,"spec_digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","queue_object_id":{queue_id},"shape_class":1,"cpu_millis":1000,"memory_mib":512,"tier":"spot","runtime":"rvisor","target_concurrency":1,"max_concurrency":2,"min_replicas":0,"max_replicas":8,"buffer_replicas":0,"scaleup_window_ms":0,"scaledown_window_ms":0,"stale_after_ms":30000,"created_at_unix_ms":1700000000000,"updated_at_unix_ms":1700000000000}}]}}"#
                        ),
                    )
                } else if method == "GET" && target == "/v1/functions/infer/status?tenant_id=1" {
                    let cur = desired_c.load(Ordering::Acquire);
                    (
                        200,
                        "OK",
                        format!(
                            r#"{{"name":"infer","revisions":[{{"revision":1,"current":true,"desired":{cur},"starting":{cur},"ready":0,"stopping":0,"queued":null,"in_flight":null,"oldest_queued_age_ms":null,"sampled_at_unix_ms":null}}]}}"#
                        ),
                    )
                } else if method == "POST" && target == "/v1/internal/functions/scale" {
                    posts_c.lock().unwrap().push(body.clone());
                    let desired = parse_json(&body)
                        .ok()
                        .and_then(|v| v.get("desired_replicas").and_then(JsonValue::as_u64))
                        .unwrap_or(0);
                    desired_c.store(desired, Ordering::Release);
                    (
                        200,
                        "OK",
                        format!(
                            r#"{{"revision":1,"desired":{desired},"starting":{desired},"ready":0,"stopping":0}}"#
                        ),
                    )
                } else {
                    (404, "Not Found", r#"{"error":"not_found"}"#.to_owned())
                };
                let raw = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(raw.as_bytes());
                let _ = stream.flush();
            }
        });

        Self {
            addr,
            scale_posts,
            seen_auth,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for StubFunctionApi {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct LocalDataServer {
    _tmp: TempDirGuard,
    handle: DataServerHandle,
}

impl LocalDataServer {
    fn start(tag: &str) -> Self {
        let tmp = TempDirGuard::new(tag);
        let log = Arc::new(
            LocalWalDataLog::open(tmp.path().join("wal"), DurabilityMode::WalBuffered)
                .expect("open wal"),
        );
        let blob_store =
            Arc::new(LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store"));
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                log,
                blob_store as Arc<dyn BlobStore>,
                Arc::new(DataSystemClock::new()),
            )
            .expect("open data service"),
        );
        let handle = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
            .expect("bind data server")
            .spawn();
        Self { _tmp: tmp, handle }
    }
}

#[test]
fn daemon_function_loop_reports_status_honours_shadow_key_file_and_max_ticks() {
    let data = LocalDataServer::start("fn-loop");
    let mut data_client = DataClient::connect(data.handle.bound_addr()).expect("connect data");
    let queue_id = data_client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "fn-app",
            "infer",
        ))
        .expect("create queue")
        .object_id;
    data_client
        .queue_put_batch(queue_id, &[b"a".as_slice(), b"b".as_slice()], false)
        .expect("enqueue 2 items");

    let tmp = TempDirGuard::new("fn-keys");
    let key_file = tmp.path().join("admin.key");
    fs::write(&key_file, "secret-admin-token\n").expect("write key file");

    // Empty / whitespace / missing key files fail closed at startup.
    let empty_key = tmp.path().join("empty.key");
    fs::write(&empty_key, "   \n").unwrap();
    let bad_cfg = AutoscalerCliConfig {
        api_addr: Some("127.0.0.1:1".parse().unwrap()),
        api_key_file: Some(empty_key),
        data_addr: Some(data.handle.bound_addr().to_string()),
        max_ticks: Some(1),
        ..AutoscalerCliConfig::default()
    };
    assert!(AutoscalerDaemonHandle::start(bad_cfg).is_err());

    // 1. Live mode: posts scale(2), authenticates via key file, reports /status, exits on /v1/shutdown.
    let api = StubFunctionApi::start(queue_id, "secret-admin-token");
    let cfg = AutoscalerCliConfig {
        status_listen: Some("127.0.0.1:0".parse().unwrap()),
        allow_insecure_local_http: true,
        tick_interval_ms: 25,
        reconcile_interval_ms: 100,
        api_addr: Some(api.addr),
        api_key_file: Some(key_file.clone()),
        data_addr: Some(data.handle.bound_addr().to_string()),
        function_interval_ms: 25,
        ..AutoscalerCliConfig::default()
    };
    let handle = AutoscalerDaemonHandle::start(cfg).expect("start live daemon");
    let status_addr = handle.status_addr().unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut status_doc = None;
    while Instant::now() < deadline {
        let (code, body) = send_http(status_addr, "GET", "/status", "");
        assert_eq!(code, 200);
        let doc = parse_json(&body).expect("valid status json");
        let posts_sent = doc
            .get("function_pools")
            .and_then(|fp| fp.get("posts_sent"))
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        if posts_sent >= 1 {
            status_doc = Some(doc);
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    let doc = status_doc.expect("function loop did not post scale decision");
    let fp = doc
        .get("function_pools")
        .expect("function_pools present in /status");
    assert_eq!(fp.get("pools_known").and_then(JsonValue::as_u64), Some(1));
    assert_eq!(fp.get("posts_sent").and_then(JsonValue::as_u64), Some(1));
    assert_eq!(fp.get("posts_failed").and_then(JsonValue::as_u64), Some(0));
    assert_eq!(fp.get("posts_refused").and_then(JsonValue::as_u64), Some(0));
    assert_eq!(
        fp.get("samples_skipped").and_then(JsonValue::as_u64),
        Some(0)
    );
    assert_eq!(
        fp.get("revisions_retired").and_then(JsonValue::as_u64),
        Some(0)
    );
    assert!(fp.get("last_round_duration_ms").is_some());
    let pools = fp
        .get("pools")
        .and_then(JsonValue::as_array)
        .expect("pools array");
    assert_eq!(pools.len(), 1);
    assert_eq!(pools[0].get_str("pool_id"), Some("fn:1:infer:r1"));
    assert_eq!(
        pools[0].get("last_desired").and_then(JsonValue::as_u64),
        Some(2)
    );
    assert_eq!(pools[0].get_str("last_api_status"), Some("200"));
    assert!(
        api.seen_auth
            .lock()
            .unwrap()
            .iter()
            .all(|h| h == "Bearer secret-admin-token")
    );

    let (code, _) = send_http(status_addr, "POST", "/v1/shutdown", "");
    assert_eq!(code, 200);
    let _ = handle.join().expect("clean shutdown");

    // 2. Shadow mode + --max-ticks 2: computes decisions, posts nothing, exits cleanly.
    let shadow_api = StubFunctionApi::start(queue_id, "secret-admin-token");
    let shadow_cfg = AutoscalerCliConfig {
        shadow: true,
        tick_interval_ms: 15,
        reconcile_interval_ms: 50,
        api_addr: Some(shadow_api.addr),
        api_key_file: Some(key_file),
        data_addr: Some(data.handle.bound_addr().to_string()),
        function_interval_ms: 15,
        max_ticks: Some(2),
        ..AutoscalerCliConfig::default()
    };
    let shadow_handle = AutoscalerDaemonHandle::start(shadow_cfg).expect("start shadow daemon");
    let shadow_snap = shadow_handle.join().expect("join shadow daemon");
    let shadow_fp = shadow_snap
        .function_pools
        .expect("function_pools snapshot present");
    assert_eq!(shadow_fp.pools_known, 1);
    assert_eq!(shadow_fp.posts_sent, 0);
    assert_eq!(shadow_fp.pools[0].last_desired, Some(2));
    assert_eq!(shadow_fp.pools[0].last_api_status, None);
    assert!(shadow_api.scale_posts.lock().unwrap().is_empty());
}
