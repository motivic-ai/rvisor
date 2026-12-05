#![forbid(unsafe_code)]

//! Hermetic CLI integration tests for Wave 2B (#2969) fleet bootstrapping:
//! - `rvisor admin release publish` (local bundle + mock S3 PUT + Ed25519 verify)
//! - `rvisor worker join` (`--dry-run` + live mock `POST /internal/v1/workers/enroll`)
//! - `rvisor admin worker onboard-ssh --dry-run` & `rvisor admin control-plane onboard-ssh --dry-run`
//! - `rvisor admin fleet diff|apply --dry-run|status|login`

use std::fs;
use std::io::BufReader;
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use rvisor::json::{JsonValue, parse_json};
use rvisor::release::{ReleaseManifest, generate_ed25519_keypair, verify_sha256sums};
use rvisor::worker_join::WorkerTomlConfig;
use rvisor_common::http1::{HttpLimits, HttpResponse, read_request, write_response};

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

#[test]
fn cli_help_and_argument_validation() {
    for sub in [
        &["worker", "--help"][..],
        &["admin", "release", "--help"][..],
        &["admin", "control-plane", "--help"][..],
        &["admin", "fleet", "--help"][..],
        &["admin", "worker", "--help"][..],
    ] {
        let out = Command::new(rvisor_bin()).args(sub).output().unwrap();
        assert!(
            out.status.success(),
            "help failed for {sub:?}: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Invalid control-plane count (2 nodes) is rejected with usage exit code 2.
    let bad_cp = Command::new(rvisor_bin())
        .args([
            "admin",
            "control-plane",
            "onboard-ssh",
            "ubuntu@10.0.0.1",
            "ubuntu@10.0.0.2",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_cp.status.code(), Some(2));

    // SSH option injection is rejected with usage exit code 2.
    let bad_ssh = Command::new(rvisor_bin())
        .args([
            "admin",
            "worker",
            "onboard-ssh",
            "-oProxyCommand=id",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_ssh.status.code(), Some(2));
}

#[test]
fn cli_release_publish_local_and_mock_s3_put_verifies_ed25519() {
    let src_dir = tempfile::tempdir().unwrap();
    let out_dir = tempfile::tempdir().unwrap();
    let key_dir = tempfile::tempdir().unwrap();

    fs::write(src_dir.path().join("rvisor-worker"), b"worker-bin-v020").unwrap();
    fs::write(src_dir.path().join("rvisor-warden"), b"warden-bin-v020").unwrap();

    let (pkcs8, expected_pub_b64) = generate_ed25519_keypair().unwrap();
    let key_path = key_dir.path().join("release.pkcs8");
    fs::write(&key_path, &pkcs8).unwrap();

    // Local mock S3 server capturing 4 PUTs (2 artifacts + SHA256SUMS + manifest.json).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let targets: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let targets_srv = Arc::clone(&targets);

    let server = thread::spawn(move || {
        for _ in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let req = read_request(&mut reader, &HttpLimits::default()).unwrap();
            assert_eq!(req.method, "PUT");
            assert!(
                req.header("authorization")
                    .unwrap_or_default()
                    .starts_with("AWS4-HMAC-SHA256 ")
            );
            targets_srv.lock().unwrap().push(req.target);
            write_response(&mut stream, &HttpResponse::new(200, "OK")).unwrap();
        }
    });

    let out = Command::new(rvisor_bin())
        .env("AWS_ACCESS_KEY_ID", "AKIA_CLI_TEST")
        .env("AWS_SECRET_ACCESS_KEY", "SECRET_CLI_TEST")
        .args([
            "--json",
            "admin",
            "release",
            "publish",
            "--version",
            "0.2.0",
            "--arch",
            "x86_64",
            "--dir",
            src_dir.path().to_str().unwrap(),
            "--signing-key",
            key_path.to_str().unwrap(),
            "--out-dir",
            out_dir.path().to_str().unwrap(),
            "--s3",
            "s3://rvisor-test-bucket/prod",
            "--endpoint",
            &format!("http://{addr}"),
            "--region",
            "us-east-1",
            "--path-style",
        ])
        .output()
        .unwrap();
    server.join().unwrap();

    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        json.get("version").and_then(JsonValue::as_str),
        Some("0.2.0")
    );
    assert_eq!(
        json.get("public_key_ed25519_b64")
            .and_then(JsonValue::as_str),
        Some(expected_pub_b64.as_str())
    );

    // Verify local bundle SHA256SUMS + Ed25519 manifest signature.
    let bundle_dir = out_dir.path().join("releases/0.2.0/x86_64");
    let sums = fs::read_to_string(bundle_dir.join("SHA256SUMS")).unwrap();
    assert_eq!(verify_sha256sums(&bundle_dir, &sums).unwrap(), 2);
    let manifest_raw = fs::read_to_string(bundle_dir.join("manifest.json")).unwrap();
    let manifest = ReleaseManifest::from_json_str(&manifest_raw).unwrap();
    manifest.verify(Some(&expected_pub_b64)).unwrap();

    // Verify atomic upload order: manifest.json landed last.
    let put_targets = targets.lock().unwrap();
    assert_eq!(put_targets.len(), 4);
    assert!(put_targets[2].ends_with("/SHA256SUMS"));
    assert!(put_targets[3].ends_with("/manifest.json"));
}

#[test]
fn cli_worker_join_dry_run_and_live_mock_enroll() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("worker.toml");
    let svid_dir = dir.path().join("svid");
    let unit_dir = dir.path().join("units");

    // 1. Dry-run succeeds without touching disk or network.
    let dry = Command::new(rvisor_bin())
        .args([
            "--json",
            "worker",
            "join",
            "--api-internal-url",
            "http://127.0.0.1:1",
            "--join-token",
            "rvj_dryrun12345",
            "--region",
            "us-east-1",
            "--spot",
            "--supervise",
            "background",
            "--config",
            cfg_path.to_str().unwrap(),
            "--svid-dir",
            svid_dir.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(!cfg_path.exists());

    // 2. Live mock POST /internal/v1/workers/enroll writes worker.toml + 0600 SVIDs + supervisor script.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let req = read_request(&mut reader, &HttpLimits::default()).unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.target, "/internal/v1/workers/enroll");

        let body = r#"{
            "worker_id": "wrk_cli_enroll_000001",
            "version": "0.2.0",
            "svid_cert_pem": "CERT-PEM",
            "svid_key_pem": "KEY-PEM",
            "trust_bundle_pem": "BUNDLE-PEM",
            "control_plane": {
                "scheduler_addr": "10.0.0.10:9001",
                "edge_addr": "10.0.0.11:9002"
            }
        }"#;
        let mut resp = HttpResponse::new(200, "OK");
        resp.headers
            .push(("Content-Type".to_owned(), "application/json".to_owned()));
        resp.body = body.as_bytes().to_vec();
        write_response(&mut stream, &resp).unwrap();
    });

    let live = Command::new(rvisor_bin())
        .args([
            "--json",
            "worker",
            "join",
            "--api-internal-url",
            &format!("http://{addr}"),
            "--join-token",
            "rvj_liveenroll1234",
            "--region",
            "eu-west-1",
            "--supervise",
            "background",
            "--config",
            cfg_path.to_str().unwrap(),
            "--svid-dir",
            svid_dir.to_str().unwrap(),
            "--unit-out-dir",
            unit_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    server.join().unwrap();

    assert!(
        live.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&live.stdout),
        String::from_utf8_lossy(&live.stderr)
    );
    let parsed_cfg = WorkerTomlConfig::parse_toml(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(parsed_cfg.region, "eu-west-1");
    assert_eq!(parsed_cfg.control_plane.scheduler_addr, "10.0.0.10:9001");
    assert!(svid_dir.join("worker.key").exists());
    assert!(unit_dir.join("rvisor-worker-supervise.sh").exists());
}

#[test]
fn cli_fleet_diff_apply_dry_run_status_and_login() {
    let dir = tempfile::tempdir().unwrap();
    let fleet_path = dir.path().join("fleet.toml");
    let cli_cfg_path = dir.path().join("cli-config.toml");

    let fleet_toml = r#"
[fleet]
name = "demo-fleet"
domain = "demo.rvisor.internal"
release_version = "0.2.0"
release_source = "s3://demo-releases"
seed_from_cp = true
max_unavailable = "10%"

[[locale]]
region = "us-east-1"

[[locale.control_plane]]
ssh = "ubuntu@10.0.0.1"
private_addr = "10.0.0.1"
advertise_addr = "198.51.100.1"

[[locale.workers]]
ssh = "ubuntu@10.0.1.1"
spot = true
supervise = "background"

[[locale]]
region = "eu-central-1"

[[locale.control_plane]]
ssh = "ubuntu@10.1.0.1"
private_addr = "10.1.0.1"
advertise_addr = "203.0.113.1"
"#;
    fs::write(&fleet_path, fleet_toml).unwrap();

    // fleet diff --json
    let diff = Command::new(rvisor_bin())
        .args([
            "--json",
            "admin",
            "fleet",
            "diff",
            fleet_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        diff.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let diff_json = parse_json(std::str::from_utf8(&diff.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        diff_json.get("noop").and_then(JsonValue::as_bool),
        Some(false)
    );
    let steps = diff_json
        .get("steps")
        .and_then(JsonValue::as_array)
        .unwrap();
    assert!(steps.len() >= 5);

    // fleet apply --dry-run
    let apply = Command::new(rvisor_bin())
        .args([
            "admin",
            "fleet",
            "apply",
            fleet_path.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(apply.status.success());
    assert!(String::from_utf8_lossy(&apply.stdout).contains("dry-run apply"));

    // fleet status --json
    let status = Command::new(rvisor_bin())
        .args([
            "--json",
            "admin",
            "fleet",
            "status",
            fleet_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(status.status.success());
    let status_json = parse_json(std::str::from_utf8(&status.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        status_json.get("name").and_then(JsonValue::as_str),
        Some("demo-fleet")
    );

    // fleet login --config-out
    let login = Command::new(rvisor_bin())
        .args([
            "--api-key",
            "rvk_demo_key_123",
            "admin",
            "fleet",
            "login",
            fleet_path.to_str().unwrap(),
            "--config-out",
            cli_cfg_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        login.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&login.stderr)
    );
    let written = fs::read_to_string(&cli_cfg_path).unwrap();
    assert!(written.contains("fleet = \"demo-fleet\""));
    assert!(written.contains("api_url = \"https://api.demo.rvisor.internal\""));
    assert!(written.contains("api_key = \"rvk_demo_key_123\""));

    // Live fleet apply and control-plane onboard-ssh execute SSH and fail cleanly when SSH fails.
    let live_apply = Command::new(rvisor_bin())
        .env("RVISOR_SSH_BIN", "/nonexistent-rvisor-ssh-bin")
        .args(["admin", "fleet", "apply", fleet_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!live_apply.status.success());
    assert!(String::from_utf8_lossy(&live_apply.stderr).contains("failed to spawn"));

    let live_cp = Command::new(rvisor_bin())
        .env("RVISOR_SSH_BIN", "/nonexistent-rvisor-ssh-bin")
        .args([
            "admin",
            "control-plane",
            "onboard-ssh",
            "ubuntu@10.0.0.1",
            "--region",
            "us-east-1",
        ])
        .output()
        .unwrap();
    assert!(!live_cp.status.success());
    assert!(String::from_utf8_lossy(&live_cp.stderr).contains("failed to spawn"));

    // onboard-ssh --dry-run must never leak the join token in stdout/JSON.
    let secret_tok = "rvj_super_secret_token_9999";
    let onboard_dry = Command::new(rvisor_bin())
        .args([
            "--json",
            "admin",
            "worker",
            "onboard-ssh",
            "ubuntu@10.0.1.9",
            "--region",
            "us-east-1",
            "--join-token",
            secret_tok,
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(
        onboard_dry.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&onboard_dry.stderr)
    );
    let onboard_out = String::from_utf8_lossy(&onboard_dry.stdout);
    assert!(onboard_out.contains("--join-token-stdin"));
    assert!(!onboard_out.contains(secret_tok));

    // worker join --join-token-stdin reads the token from stdin cleanly.
    use std::io::Write as _;
    use std::process::Stdio;
    let mut child = Command::new(rvisor_bin())
        .args([
            "worker",
            "join",
            "--dry-run",
            "--api-internal-url",
            "http://127.0.0.1:9999",
            "--join-token-stdin",
            "--region",
            "us-east-1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{secret_tok}\n").as_bytes())
        .unwrap();
    let join_stdin_out = child.wait_with_output().unwrap();
    assert!(
        join_stdin_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&join_stdin_out.stderr)
    );
}
