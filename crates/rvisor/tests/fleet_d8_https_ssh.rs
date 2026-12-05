#![forbid(unsafe_code)]

//! Wave 3A D8 CLI integration tests (`#2969`):
//! 1. Live HTTPS (`rustls`) S3 PUT upload & enrollment against in-process TLS 1.3 servers with `--ca-cert`.
//! 2. `rvisor worker join --enroll-url https://... --ca-cert ... --output-dir <tmp> --systemd-dir <tmp>/systemd --start`
//!    with a fake `RVISOR_SYSTEMCTL_BIN` script verifying explicit relay CLI flags (NO `--config` on relays!),
//!    `rvisor_worker::load_worker_toml`, and `systemctl` invocations.
//! 3. Non-dry-run `rvisor admin fleet apply`, `rvisor admin control-plane onboard-ssh`, and
//!    `rvisor admin worker onboard-ssh` with a fake `RVISOR_SSH_BIN` script verifying real SSH execution,
//!    stdin secret delivery (never in argv), and clean failure on non-zero exit.

use std::fs;
use std::io::{BufReader, Write};
use std::net::TcpListener;
#[cfg(unix)]
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
#[cfg(unix)]
use rvisor::json::{JsonValue, parse_json};
use rvisor_common::http1::{HttpLimits, HttpResponse, read_request, write_response};
#[cfg(unix)]
use rvisor_worker::load_worker_toml;

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

struct EphemeralTlsServerCert {
    ca_cert_pem: Vec<u8>,
    server_config: Arc<rustls::ServerConfig>,
}

fn generate_ephemeral_tls_server_cert(ca_cn: &str) -> EphemeralTlsServerCert {
    let tmp = tempfile::tempdir().expect("create tempdir for test certs");
    let ca_key = tmp.path().join("ca.key.pem");
    let ca_cert_pem_path = tmp.path().join("ca.cert.pem");
    let leaf_key_pem = tmp.path().join("leaf.key.pem");
    let leaf_key_der = tmp.path().join("leaf.key.der");
    let leaf_csr = tmp.path().join("leaf.csr");
    let leaf_ext = tmp.path().join("leaf.ext");
    let leaf_cert_der = tmp.path().join("leaf.cert.der");

    let run_openssl = |args: &[&str]| {
        let out = Command::new("openssl")
            .args(args)
            .output()
            .expect("spawn openssl");
        assert!(
            out.status.success(),
            "openssl {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run_openssl(&[
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        ca_key.to_str().unwrap(),
        "-out",
        ca_cert_pem_path.to_str().unwrap(),
        "-days",
        "1",
        "-subj",
        &format!("/CN={ca_cn}"),
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign,cRLSign",
    ]);
    run_openssl(&[
        "req",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        leaf_key_pem.to_str().unwrap(),
        "-out",
        leaf_csr.to_str().unwrap(),
        "-subj",
        "/CN=localhost",
    ]);
    run_openssl(&[
        "pkcs8",
        "-topk8",
        "-nocrypt",
        "-in",
        leaf_key_pem.to_str().unwrap(),
        "-outform",
        "DER",
        "-out",
        leaf_key_der.to_str().unwrap(),
    ]);
    fs::write(
        &leaf_ext,
        "basicConstraints=critical,CA:FALSE\n\
         keyUsage=critical,digitalSignature\n\
         extendedKeyUsage=serverAuth\n\
         subjectAltName=IP:127.0.0.1,DNS:localhost\n",
    )
    .expect("write leaf.ext");
    run_openssl(&[
        "x509",
        "-req",
        "-in",
        leaf_csr.to_str().unwrap(),
        "-CA",
        ca_cert_pem_path.to_str().unwrap(),
        "-CAkey",
        ca_key.to_str().unwrap(),
        "-CAcreateserial",
        "-outform",
        "DER",
        "-out",
        leaf_cert_der.to_str().unwrap(),
        "-days",
        "1",
        "-extfile",
        leaf_ext.to_str().unwrap(),
    ]);

    let ca_cert_pem = fs::read(&ca_cert_pem_path).expect("read ca.cert.pem");
    let leaf_cert = CertificateDer::from(fs::read(&leaf_cert_der).expect("read leaf.cert.der"));
    let leaf_key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        fs::read(&leaf_key_der).expect("read leaf.key.der"),
    ));

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("ring provider supports default TLS versions")
        .with_no_client_auth()
        .with_single_cert(vec![leaf_cert], leaf_key)
        .expect("build ServerConfig");

    EphemeralTlsServerCert {
        ca_cert_pem,
        server_config: Arc::new(server_config),
    }
}

#[cfg(unix)]
fn write_executable_script(path: &Path, content: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, content).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x script");
}

#[test]
fn cli_https_s3_release_publish_with_ca_cert_and_untrusted_rejection() {
    let tls = generate_ephemeral_tls_server_cert("rvisor-s3-cli-test-ca");
    let untrusted = generate_ephemeral_tls_server_cert("rvisor-s3-untrusted-ca");

    let work = tempfile::tempdir().unwrap();
    let src_dir = work.path().join("src");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("rvisor-worker"), b"worker-bin-https").unwrap();
    let ca_path = work.path().join("ca.pem");
    let bad_ca_path = work.path().join("bad-ca.pem");
    fs::write(&ca_path, &tls.ca_cert_pem).unwrap();
    fs::write(&bad_ca_path, &untrusted.ca_cert_pem).unwrap();

    // 3 PUTs (rvisor-worker, SHA256SUMS, manifest.json) + 1 rejected untrusted handshake.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&tls.server_config);
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured);

    let server = thread::spawn(move || {
        for _ in 0..3 {
            let (tcp, _) = listener.accept().unwrap();
            let conn = rustls::ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
            let mut reader = BufReader::new(rustls::StreamOwned::new(conn, tcp));
            let req = read_request(&mut reader, &HttpLimits::default()).unwrap();
            assert_eq!(req.method, "PUT");
            captured_srv.lock().unwrap().push(req.target);
            let mut stream = reader.into_inner();
            write_response(&mut stream, &HttpResponse::new(200, "OK")).unwrap();
            let _ = stream.flush();
        }
        if let Ok((tcp, _)) = listener.accept() {
            let conn = rustls::ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
            let mut reader = BufReader::new(rustls::StreamOwned::new(conn, tcp));
            let _ = read_request(&mut reader, &HttpLimits::default());
        }
    });

    let ok = Command::new(rvisor_bin())
        .env("AWS_ACCESS_KEY_ID", "AKIA_HTTPS")
        .env("AWS_SECRET_ACCESS_KEY", "SECRET_HTTPS")
        .args([
            "--json",
            "admin",
            "release",
            "publish",
            "--version",
            "0.3.0",
            "--arch",
            "x86_64",
            "--dir",
            src_dir.to_str().unwrap(),
            "--s3",
            "s3://https-releases/prod",
            "--endpoint",
            &format!("https://{addr}"),
            "--region",
            "us-east-1",
            "--path-style",
            "--ca-cert",
            ca_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "HTTPS release publish failed: stdout={} stderr={}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );

    let bad = Command::new(rvisor_bin())
        .env("AWS_ACCESS_KEY_ID", "AKIA_HTTPS")
        .env("AWS_SECRET_ACCESS_KEY", "SECRET_HTTPS")
        .args([
            "admin",
            "release",
            "publish",
            "--version",
            "0.3.0",
            "--arch",
            "x86_64",
            "--dir",
            src_dir.to_str().unwrap(),
            "--s3",
            "s3://https-releases/prod",
            "--endpoint",
            &format!("https://{addr}"),
            "--region",
            "us-east-1",
            "--path-style",
            "--ca-cert",
            bad_ca_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !bad.status.success(),
        "HTTPS release publish with untrusted CA must fail"
    );

    server.join().unwrap();
    let targets = captured.lock().unwrap();
    assert_eq!(targets.len(), 3);
    assert!(targets[1].ends_with("/SHA256SUMS"));
    assert!(targets[2].ends_with("/manifest.json"));
}

#[cfg(unix)]
#[test]
fn cli_https_worker_join_materializes_explicit_relay_units_and_invokes_systemctl() {
    let tls = generate_ephemeral_tls_server_cert("rvisor-enroll-tls-ca");
    let work = tempfile::tempdir().unwrap();
    let ca_path = work.path().join("ca.pem");
    let out_dir = work.path().join("etc-rvisor");
    let systemd_dir = work.path().join("systemd");
    let systemctl_log = work.path().join("systemctl.log");
    let fake_systemctl = work.path().join("fake-systemctl.sh");
    fs::write(&ca_path, &tls.ca_cert_pem).unwrap();

    write_executable_script(
        &fake_systemctl,
        &format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$*\" >> '{}'\n",
            systemctl_log.display()
        ),
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&tls.server_config);

    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let conn = rustls::ServerConnection::new(srv_cfg).unwrap();
        let mut reader = BufReader::new(rustls::StreamOwned::new(conn, tcp));
        let req = read_request(&mut reader, &HttpLimits::default()).unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.target, "/v1/enroll");

        let mut resp = HttpResponse::new(200, "OK");
        resp.headers
            .push(("Content-Type".to_owned(), "application/json".to_owned()));
        resp.body = br#"{
            "version": "0.3.0",
            "worker_id": "worker-https-01",
            "spiffe_uri": "spiffe://rvisor.prod/region/us-east-1/worker/worker-https-01",
            "svid_cert_pem": "-----BEGIN CERTIFICATE-----\nCERT\n-----END CERTIFICATE-----\n",
            "svid_key_pem": "-----BEGIN PRIVATE KEY-----\nKEY\n-----END PRIVATE KEY-----\n",
            "trust_bundle_pem": "-----BEGIN CERTIFICATE-----\nROOT\n-----END CERTIFICATE-----\n",
            "expires_at_unix_secs": 1750003600,
            "control_plane": {
                "api_internal_url": "https://api.us-east-1.rvisor.prod:8443",
                "scheduler_addr": "10.0.0.10:7001",
                "edge_addr": "10.0.0.11:7002",
                "data_addr": "10.0.0.12:7003",
                "registry_addr": "10.0.0.13:7004",
                "volume_addr": "10.0.0.14:7005"
            }
        }"#
        .to_vec();
        let mut stream = reader.into_inner();
        write_response(&mut stream, &resp).unwrap();
        let _ = stream.flush();
    });

    let out = Command::new(rvisor_bin())
        .env("RVISOR_SYSTEMCTL_BIN", &fake_systemctl)
        .args([
            "--json",
            "worker",
            "join",
            "--enroll-url",
            &format!("https://{addr}"),
            "--ca-cert",
            ca_path.to_str().unwrap(),
            "--join-token",
            "rvj_https_join_token_01",
            "--region",
            "us-east-1",
            "--output-dir",
            out_dir.to_str().unwrap(),
            "--systemd-dir",
            systemd_dir.to_str().unwrap(),
            "--start",
        ])
        .output()
        .unwrap();
    server.join().unwrap();

    assert!(
        out.status.success(),
        "worker join failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(json.get("started").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(
        json.get("supervise").and_then(JsonValue::as_str),
        Some("systemd")
    );

    // 1. Canonical worker.toml loads cleanly with rvisor-worker's #3100 loader.
    let worker_toml = load_worker_toml(&out_dir.join("worker.toml")).expect("load_worker_toml");
    assert_eq!(worker_toml.region.as_deref(), Some("us-east-1"));
    assert_eq!(
        worker_toml.worker.identity.as_deref(),
        Some("worker-https-01")
    );
    assert_eq!(
        worker_toml.svid.trust_domain.as_deref(),
        Some("rvisor.prod")
    );

    // 2. Worker unit has --config; relay units have explicit CLI flags and NEVER --config.
    let worker_unit = fs::read_to_string(systemd_dir.join("rvisor-worker.service")).unwrap();
    assert!(worker_unit.contains("--config "));

    let data_unit = fs::read_to_string(systemd_dir.join("rvisor-worker-data.service")).unwrap();
    assert!(!data_unit.contains("--config"));
    assert!(data_unit.contains("--listen unix:///run/rvisor/data.sock"));
    assert!(data_unit.contains("--data-addr 10.0.0.12:7003"));
    assert!(data_unit.contains("--tls-trust-domain rvisor.prod"));
    assert!(data_unit.contains("--tls-region us-east-1"));

    let pager_unit = fs::read_to_string(systemd_dir.join("rvisor-worker-pager.service")).unwrap();
    assert!(!pager_unit.contains("--config"));
    assert!(pager_unit.contains("--socket /run/rvisor/pager.sock"));
    assert!(pager_unit.contains("--cache-dir /var/lib/rvisor/pager-cache"));
    assert!(pager_unit.contains("--volume-addr 10.0.0.14:7005"));
    assert!(pager_unit.contains("--tls-trust-domain rvisor.prod"));
    assert!(pager_unit.contains("--tls-region us-east-1"));

    // 3. Fake systemctl recorded daemon-reload + enable --now for all 3 units.
    let calls = fs::read_to_string(&systemctl_log).unwrap();
    let lines: Vec<&str> = calls.lines().collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0], "daemon-reload");
    assert_eq!(
        lines[1],
        "enable --now rvisor-worker.service rvisor-worker-data.service rvisor-worker-pager.service"
    );
}

#[cfg(unix)]
#[test]
fn cli_live_fleet_apply_and_onboard_ssh_execute_ssh_and_pipe_secrets_on_stdin() {
    let work = tempfile::tempdir().unwrap();
    let ssh_log = work.path().join("ssh.log");
    let fake_ssh = work.path().join("fake-ssh.sh");
    let failing_ssh = work.path().join("failing-ssh.sh");
    let fleet_path = work.path().join("fleet.toml");

    write_executable_script(
        &fake_ssh,
        &format!(
            "#!/bin/sh\nset -eu\nSTDIN_DATA=$(cat)\nprintf 'ARGV=%s | STDIN=%s\\n' \"$*\" \"$STDIN_DATA\" >> '{}'\n",
            ssh_log.display()
        ),
    );
    write_executable_script(
        &failing_ssh,
        "#!/bin/sh\necho 'remote failure with rvj_secret_never_leak_99' >&2\nexit 42\n",
    );

    let fleet_toml = r#"
[fleet]
name = "live-ssh-fleet"
domain = "live.rvisor.internal"
release_version = "0.3.0"
release_source = "s3://live-releases"
seed_from_cp = false
max_unavailable = "1"

[[locale]]
region = "us-east-1"

[[locale.control_plane]]
ssh = "ubuntu@10.0.0.1"

[[locale.edge]]
ssh = "ubuntu@10.0.0.2"

[[locale.workers]]
ssh = "ubuntu@10.0.1.1"
spot = false
supervise = "systemd"

[[locale.workers]]
ssh = "ubuntu@10.0.1.2"
spot = true
supervise = "background"
"#;
    fs::write(&fleet_path, fleet_toml).unwrap();

    // 1. Live `rvisor admin control-plane onboard-ssh` executes SSH on CP + edge.
    let cp_out = Command::new(rvisor_bin())
        .env("RVISOR_SSH_BIN", &fake_ssh)
        .args([
            "--json",
            "admin",
            "control-plane",
            "onboard-ssh",
            "ubuntu@10.0.0.1",
            "--edge",
            "ubuntu@10.0.0.2",
            "--region",
            "us-east-1",
        ])
        .output()
        .unwrap();
    assert!(
        cp_out.status.success(),
        "cp onboard-ssh failed: stdout={} stderr={}",
        String::from_utf8_lossy(&cp_out.stdout),
        String::from_utf8_lossy(&cp_out.stderr)
    );

    // 2. Live `rvisor admin worker onboard-ssh` pipes join token on stdin, NEVER in argv.
    let secret_tok = "rvj_stdin_only_secret_12345";
    let worker_out = Command::new(rvisor_bin())
        .env("RVISOR_SSH_BIN", &fake_ssh)
        .args([
            "--json",
            "admin",
            "worker",
            "onboard-ssh",
            "ubuntu@10.0.1.99",
            "--region",
            "us-east-1",
            "--join-token",
            secret_tok,
        ])
        .output()
        .unwrap();
    assert!(
        worker_out.status.success(),
        "worker onboard-ssh failed: stdout={} stderr={}",
        String::from_utf8_lossy(&worker_out.stdout),
        String::from_utf8_lossy(&worker_out.stderr)
    );

    // 3. Live `rvisor admin fleet apply` executes SSH across CP, edge, and both workers.
    let apply_out = Command::new(rvisor_bin())
        .env("RVISOR_SSH_BIN", &fake_ssh)
        .args([
            "--json",
            "admin",
            "fleet",
            "apply",
            fleet_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        apply_out.status.success(),
        "fleet apply failed: stdout={} stderr={}",
        String::from_utf8_lossy(&apply_out.stdout),
        String::from_utf8_lossy(&apply_out.stderr)
    );
    let apply_json = parse_json(std::str::from_utf8(&apply_out.stdout).unwrap().trim()).unwrap();
    let executed_hosts = apply_json
        .get("executed_hosts")
        .and_then(JsonValue::as_array)
        .unwrap();
    assert_eq!(executed_hosts.len(), 4);

    let log_text = fs::read_to_string(&ssh_log).unwrap();
    // CP onboard (2) + worker onboard (1) + fleet apply (4) = 7 SSH invocations.
    let lines: Vec<&str> = log_text.lines().collect();
    assert_eq!(lines.len(), 7, "expected 7 SSH calls, got:\n{log_text}");

    let worker_line = lines[2];
    let (argv_part, stdin_part) = worker_line.split_once(" | STDIN=").unwrap();
    assert!(argv_part.contains("ubuntu@10.0.1.99"));
    assert!(argv_part.contains("--join-token-stdin"));
    assert!(
        !argv_part.contains(secret_tok),
        "join token must NEVER appear in SSH argv"
    );
    assert_eq!(stdin_part, secret_tok);

    // 4. Non-zero remote SSH exit fails cleanly and redacts stdin_secret from errors.
    let fail_out = Command::new(rvisor_bin())
        .env("RVISOR_SSH_BIN", &failing_ssh)
        .args([
            "admin",
            "worker",
            "onboard-ssh",
            "ubuntu@10.0.1.99",
            "--region",
            "us-east-1",
            "--join-token",
            "rvj_secret_never_leak_99",
        ])
        .output()
        .unwrap();
    assert!(!fail_out.status.success());
    let fail_stderr = String::from_utf8_lossy(&fail_out.stderr);
    assert!(!fail_stderr.contains("rvj_secret_never_leak_99"));
    assert!(fail_stderr.contains("<redacted>"));
}
