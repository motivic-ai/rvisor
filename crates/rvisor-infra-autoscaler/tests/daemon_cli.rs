#![forbid(unsafe_code)]

//! Unit and black-box CLI tests for the production `rvisor-infra-autoscaler` daemon (Phase 3B.2).

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_autoscaler::daemon::{
    AutoscalerCliConfig, AutoscalerDaemonHandle, CliAction, DriverKind, MAX_HTTP_BODY_BYTES,
    parse_args_from,
};
use rvisor_infra_autoscaler::json::{JsonValue, parse_json};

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
        ("aws", DriverKind::Aws),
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

    let action = parse_args_from([
        "--driver=sim",
        "--region",
        "us-west-2",
        "--status-listen",
        "127.0.0.1:0",
        "--addr-file",
        "/tmp/status.addr",
        "--spot-notice-listen=127.0.0.1:0",
        "--spot-notice-addr-file=/tmp/spot.addr",
        "--shadow",
        "--tick-interval-ms",
        "50",
        "--reconcile-interval-ms",
        "250",
        "--membership-addr",
        "127.0.0.1:9001,127.0.0.1:9002",
        "--membership-addr",
        "127.0.0.1:9003",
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
    assert!(cfg.shadow);
    assert_eq!(cfg.tick_interval_ms, 50);
    assert_eq!(cfg.reconcile_interval_ms, 250);
    assert_eq!(cfg.membership_addrs.len(), 3);
    assert_eq!(cfg.max_ticks, Some(10));

    let CliAction::Run(once_cfg) = parse_args_from(["--once"]).unwrap() else {
        panic!("expected CliAction::Run");
    };
    assert_eq!(once_cfg.max_ticks, Some(1));
}

#[test]
fn parse_args_rejects_invalid_inputs() {
    let invalid_cases: &[&[&str]] = &[
        &["--driver", "invalid-cloud"],
        &["--region", "   "],
        &["--tick-interval-ms", "0"],
        &["--tick-interval-ms", "not-a-num"],
        &["--reconcile-interval-ms", "0"],
        &["--max-ticks", "0"],
        &["--status-listen", "not-an-addr"],
        &["--spot-notice-listen", "127.0.0.1:99999"],
        &["--addr-file", "/tmp/a.addr"],
        &["--spot-notice-addr-file", "/tmp/b.addr"],
        &["--membership-addr", "bad-addr"],
        &["--membership-addr", ","],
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
}
