#![forbid(unsafe_code)]

//! CLI integration tests for `rvisor ingress acme-set|acme-get|cert-store|cert-list|cert-get`
//! against both the in-process simulator (`SimServer`) and (when built) live `rvisor-infra-api`.

use rvisor::json::{JsonValue, parse_json};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use rvisor::sim::{SimConfig, SimServer};

const SAMPLE_CERT_PEM: &str =
    "-----BEGIN CERTIFICATE-----\nMIIBCLICERTDATA\n-----END CERTIFICATE-----\n";
const SECRET_KEY_SENTINEL: &str = "CLI_SUPER_SECRET_PRIVATE_KEY_DO_NOT_LEAK_42";
const SAMPLE_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----\nCLI_SUPER_SECRET_PRIVATE_KEY_DO_NOT_LEAK_42\n-----END PRIVATE KEY-----\n";

fn tempdir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-cli-ingress-certs-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

fn run_cli_with_internal(
    url: &str,
    internal_url: Option<&str>,
    api_key: Option<&str>,
    args: &[&str],
) -> Output {
    let mut cmd = Command::new(rvisor_bin());
    cmd.env_remove("RVISOR_API_URL")
        .env_remove("RVISOR_INTERNAL_URL")
        .env_remove("RVISOR_GATEWAY_URL")
        .env_remove("RVISOR_PLATFORM_GATEWAY_URL")
        .env_remove("RVISOR_API_KEY")
        .env_remove("RVISOR_RPC_URL")
        .arg("--url")
        .arg(url);
    if let Some(iurl) = internal_url {
        cmd.arg("--internal-url").arg(iurl);
    }
    if let Some(key) = api_key {
        cmd.arg("--api-key").arg(key);
    }
    cmd.args(args);
    cmd.output().expect("execute rvisor CLI")
}

fn run_cli(url: &str, api_key: Option<&str>, args: &[&str]) -> Output {
    run_cli_with_internal(url, None, api_key, args)
}

fn assert_no_key_leak(out: &Output, label: &str) {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stdout.contains(SECRET_KEY_SENTINEL),
        "{label} stdout leaked private key: {stdout}"
    );
    assert!(
        !stderr.contains(SECRET_KEY_SENTINEL),
        "{label} stderr leaked private key: {stderr}"
    );
}

#[test]
fn cli_ingress_acme_and_certs_against_sim() {
    let sim = SimServer::start(SimConfig {
        api_key: Some("rvk_sim_test_key".to_owned()),
        ..SimConfig::default()
    })
    .expect("start sim");
    let url = sim.api_url();
    let key = Some("rvk_sim_test_key");

    let dir = tempdir("sim");
    let cert_path = dir.path().join("cert.pem");
    let key_path = dir.path().join("key.pem");
    fs::write(&cert_path, SAMPLE_CERT_PEM).unwrap();
    fs::write(&key_path, SAMPLE_KEY_PEM).unwrap();
    let cert_path_s = cert_path.to_str().unwrap();
    let key_path_s = key_path.to_str().unwrap();

    // 1. acme-set & acme-get (JSON and human).
    let r_set = run_cli(
        &url,
        key,
        &[
            "--json",
            "admin",
            "ingress",
            "acme-set",
            "cli.example.com",
            "tok_cli_1",
            "tok_cli_1.thumb",
        ],
    );
    assert!(
        r_set.status.success(),
        "acme-set failed: {}",
        String::from_utf8_lossy(&r_set.stderr)
    );
    let v_set = parse_json(std::str::from_utf8(&r_set.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        v_set.get("hostname").and_then(JsonValue::as_str),
        Some("cli.example.com")
    );
    assert_eq!(
        v_set.get("token").and_then(JsonValue::as_str),
        Some("tok_cli_1")
    );
    assert_eq!(
        v_set.get("key_authorization").and_then(JsonValue::as_str),
        Some("tok_cli_1.thumb")
    );

    let r_get = run_cli(
        &url,
        key,
        &[
            "admin",
            "ingress",
            "acme-get",
            "cli.example.com",
            "tok_cli_1",
        ],
    );
    assert!(
        r_get.status.success(),
        "acme-get failed: {}",
        String::from_utf8_lossy(&r_get.stderr)
    );
    let s_get = String::from_utf8_lossy(&r_get.stdout);
    assert!(s_get.contains("key_authorization: tok_cli_1.thumb"));

    // 1b. acme-set & acme-get with RFC 8555 base64url token starting with `-` using `--` escape.
    let r_dash_no_escape = run_cli(
        &url,
        key,
        &[
            "admin",
            "ingress",
            "acme-set",
            "cli.example.com",
            "-abc123",
            "-abc123.thumb",
        ],
    );
    assert_eq!(r_dash_no_escape.status.code(), Some(2));

    let r_dash_set = run_cli(
        &url,
        key,
        &[
            "--json",
            "admin",
            "ingress",
            "acme-set",
            "--",
            "cli.example.com",
            "-abc123",
            "-abc123.thumb",
        ],
    );
    assert!(
        r_dash_set.status.success(),
        "acme-set with -- failed: {}",
        String::from_utf8_lossy(&r_dash_set.stderr)
    );
    let v_dash_set = parse_json(std::str::from_utf8(&r_dash_set.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        v_dash_set.get("token").and_then(JsonValue::as_str),
        Some("-abc123")
    );
    assert_eq!(
        v_dash_set
            .get("key_authorization")
            .and_then(JsonValue::as_str),
        Some("-abc123.thumb")
    );

    let r_dash_get = run_cli(
        &url,
        key,
        &[
            "--json",
            "admin",
            "ingress",
            "acme-get",
            "--",
            "cli.example.com",
            "-abc123",
        ],
    );
    assert!(
        r_dash_get.status.success(),
        "acme-get with -- failed: {}",
        String::from_utf8_lossy(&r_dash_get.stderr)
    );
    let v_dash_get = parse_json(std::str::from_utf8(&r_dash_get.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        v_dash_get.get("token").and_then(JsonValue::as_str),
        Some("-abc123")
    );
    assert_eq!(
        v_dash_get
            .get("key_authorization")
            .and_then(JsonValue::as_str),
        Some("-abc123.thumb")
    );

    // 2. cert-store via --cert-file / --key-file (JSON; server assigns cert-*).
    let r_store = run_cli(
        &url,
        key,
        &[
            "--json",
            "admin",
            "ingress",
            "cert-store",
            "--cert-file",
            cert_path_s,
            "--key-file",
            key_path_s,
            "--hostname",
            "cli.example.com",
            "--expires-at-unix-ms",
            "1999000000000",
        ],
    );
    assert!(
        r_store.status.success(),
        "cert-store failed: {}",
        String::from_utf8_lossy(&r_store.stderr)
    );
    assert_no_key_leak(&r_store, "cert-store json");
    let v_store = parse_json(std::str::from_utf8(&r_store.stdout).unwrap().trim()).unwrap();
    let cert_id = v_store
        .get("cert_id")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned();
    assert!(
        cert_id.starts_with("cert-"),
        "unexpected cert_id: {cert_id}"
    );
    assert_eq!(
        v_store.get("hostname").and_then(JsonValue::as_str),
        Some("cli.example.com")
    );
    assert!(v_store.get("private_key").is_none());

    // 3. cert-list (human & JSON).
    let r_list_json = run_cli(&url, key, &["--json", "admin", "ingress", "cert-list"]);
    assert!(r_list_json.status.success());
    assert_no_key_leak(&r_list_json, "cert-list json");
    let v_list = parse_json(std::str::from_utf8(&r_list_json.stdout).unwrap().trim()).unwrap();
    let certs = v_list
        .get("certificates")
        .and_then(JsonValue::as_array)
        .expect("certificates array");
    assert_eq!(certs.len(), 1);
    assert_eq!(
        certs[0].get("cert_id").and_then(JsonValue::as_str),
        Some(cert_id.as_str())
    );

    let r_list_text = run_cli(&url, key, &["admin", "ingress", "cert-list"]);
    assert!(r_list_text.status.success());
    assert_no_key_leak(&r_list_text, "cert-list human");
    let s_list = String::from_utf8_lossy(&r_list_text.stdout);
    assert!(s_list.contains(&format!("cert_id={cert_id}")));

    // 4. cert-get (human & JSON).
    let r_get_cert = run_cli(&url, key, &["admin", "ingress", "cert-get", &cert_id]);
    assert!(r_get_cert.status.success());
    assert_no_key_leak(&r_get_cert, "cert-get human");
    let s_cert = String::from_utf8_lossy(&r_get_cert.stdout);
    assert!(s_cert.contains(&format!("cert_id: {cert_id}")));
    assert!(s_cert.contains("hostname: cli.example.com"));

    // 4b. Wildcard cert stored via `--wildcard` on internal routes and queried via `--wildcard`.
    let r_store_wc = run_cli(
        &url,
        key,
        &[
            "--json",
            "admin",
            "ingress",
            "cert-store",
            "--cert-file",
            cert_path_s,
            "--key-file",
            key_path_s,
            "--wildcard",
        ],
    );
    assert!(
        r_store_wc.status.success(),
        "wildcard cert-store failed: {}",
        String::from_utf8_lossy(&r_store_wc.stderr)
    );
    assert_no_key_leak(&r_store_wc, "wildcard cert-store json");
    let v_wc = parse_json(std::str::from_utf8(&r_store_wc.stdout).unwrap().trim()).unwrap();
    let wc_cert_id = v_wc
        .get("cert_id")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned();
    assert!(
        wc_cert_id.starts_with("cert-"),
        "unexpected wildcard cert_id: {wc_cert_id}"
    );
    assert_eq!(v_wc.get("tenant_id").and_then(JsonValue::as_u64), Some(0));
    assert_eq!(
        v_wc.get("is_wildcard").and_then(JsonValue::as_bool),
        Some(true)
    );

    let r_list_wc = run_cli(
        &url,
        key,
        &["--json", "admin", "ingress", "cert-list", "--wildcard"],
    );
    assert!(
        r_list_wc.status.success(),
        "cert-list --wildcard failed: {}",
        String::from_utf8_lossy(&r_list_wc.stderr)
    );
    assert_no_key_leak(&r_list_wc, "cert-list --wildcard");
    let v_list_wc = parse_json(std::str::from_utf8(&r_list_wc.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        v_list_wc.get("tenant_id").and_then(JsonValue::as_u64),
        Some(0)
    );
    let wc_certs = v_list_wc
        .get("certificates")
        .and_then(JsonValue::as_array)
        .expect("wildcard certificates array");
    assert_eq!(wc_certs.len(), 1);
    assert_eq!(
        wc_certs[0].get("cert_id").and_then(JsonValue::as_str),
        Some(wc_cert_id.as_str())
    );

    let r_get_wc = run_cli(
        &url,
        key,
        &[
            "--json",
            "admin",
            "ingress",
            "cert-get",
            &wc_cert_id,
            "--wildcard",
        ],
    );
    assert!(
        r_get_wc.status.success(),
        "cert-get --wildcard failed: {}",
        String::from_utf8_lossy(&r_get_wc.stderr)
    );
    assert_no_key_leak(&r_get_wc, "cert-get --wildcard");
    let v_get_wc = parse_json(std::str::from_utf8(&r_get_wc.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        v_get_wc.get("cert_id").and_then(JsonValue::as_str),
        Some(wc_cert_id.as_str())
    );
    assert_eq!(
        v_get_wc.get("tenant_id").and_then(JsonValue::as_u64),
        Some(0)
    );
    assert_eq!(
        v_get_wc.get("is_wildcard").and_then(JsonValue::as_bool),
        Some(true)
    );

    // 5. Usage/validation errors.
    let r_missing_key = run_cli(
        &url,
        key,
        &["admin", "ingress", "cert-store", "--cert-file", cert_path_s],
    );
    assert_eq!(r_missing_key.status.code(), Some(2));

    let r_both_certs = run_cli(
        &url,
        key,
        &[
            "admin",
            "ingress",
            "cert-store",
            "--cert-file",
            cert_path_s,
            "--cert-pem",
            SAMPLE_CERT_PEM,
            "--key-file",
            key_path_s,
        ],
    );
    assert_eq!(r_both_certs.status.code(), Some(2));

    let r_unexpected_pos = run_cli(
        &url,
        key,
        &[
            "admin",
            "ingress",
            "cert-store",
            "0",
            "--cert-file",
            cert_path_s,
            "--key-file",
            key_path_s,
        ],
    );
    assert_eq!(r_unexpected_pos.status.code(), Some(2));
    assert_no_key_leak(&r_unexpected_pos, "cert-store unexpected positional error");
}

struct LiveApi {
    child: Child,
    http_url: String,
    internal_url: String,
    _dir: tempfile::TempDir,
}

impl Drop for LiveApi {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn api_bin() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let profile = exe.ancestors().find(|p| {
        matches!(
            p.file_name().and_then(|s| s.to_str()),
            Some("debug" | "release")
        )
    })?;
    let bin = profile.join("rvisor-infra-api");
    bin.is_file().then_some(bin)
}

#[test]
fn cli_ingress_acme_and_certs_against_live_api() {
    let Some(bin) = api_bin() else {
        eprintln!("skipping live CLI test: build `rvisor-infra-api` first");
        return;
    };
    let dir = tempdir("live");
    let admin_key = "rvk_cli_live_ingress_certs_admin";
    let mut cmd = Command::new(bin);
    cmd.args([
        "--listen",
        "127.0.0.1:0",
        "--internal-listen",
        "127.0.0.1:0",
    ])
    .arg("--state-dir")
    .arg(dir.path().join("state"))
    .args(["--api-key", admin_key, "--ready-timeout-ms", "200"])
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    let mut api = LiveApi {
        child: cmd.spawn().expect("spawn rvisor-infra-api"),
        http_url: String::new(),
        internal_url: String::new(),
        _dir: dir,
    };
    let stdout = api.child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    while api.http_url.is_empty() || api.internal_url.is_empty() {
        let line = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("rvisor-infra-api did not report listening and internal_listen addresses");
        if let Some(addr) = line.strip_prefix("listening=") {
            api.http_url = format!("http://{addr}");
        } else if let Some(addr) = line.strip_prefix("internal_listen=") {
            api.internal_url = format!("http://{addr}");
        }
    }

    let cert_path = api._dir.path().join("cert.pem");
    let key_path = api._dir.path().join("key.pem");
    fs::write(&cert_path, SAMPLE_CERT_PEM).unwrap();
    fs::write(&key_path, SAMPLE_KEY_PEM).unwrap();

    let host = "cli-live.example.com";
    let r_reg = run_cli_with_internal(
        &api.http_url,
        Some(&api.internal_url),
        Some(admin_key),
        &["--json", "admin", "ingress", "domain-register", host],
    );
    assert!(r_reg.status.success());
    let v_reg = parse_json(std::str::from_utf8(&r_reg.stdout).unwrap().trim()).unwrap();
    let txt_token = v_reg
        .get("txt_token")
        .and_then(JsonValue::as_str)
        .expect("txt_token");

    let r_acme_set = run_cli_with_internal(
        &api.http_url,
        Some(&api.internal_url),
        Some(admin_key),
        &[
            "--json",
            "admin",
            "ingress",
            "acme-set",
            host,
            "live_tok",
            "live_tok.auth",
        ],
    );
    assert!(
        r_acme_set.status.success(),
        "acme-set failed: {}",
        String::from_utf8_lossy(&r_acme_set.stderr)
    );

    let r_acme_get = run_cli_with_internal(
        &api.http_url,
        Some(&api.internal_url),
        Some(admin_key),
        &["--json", "admin", "ingress", "acme-get", host, "live_tok"],
    );
    assert!(r_acme_get.status.success());
    let v_acme = parse_json(std::str::from_utf8(&r_acme_get.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        v_acme.get("key_authorization").and_then(JsonValue::as_str),
        Some("live_tok.auth")
    );

    let r_ver = run_cli_with_internal(
        &api.http_url,
        Some(&api.internal_url),
        Some(admin_key),
        &[
            "--json",
            "admin",
            "ingress",
            "domain-verify",
            host,
            "--txt-token",
            txt_token,
        ],
    );
    assert!(r_ver.status.success());

    let r_store = run_cli_with_internal(
        &api.http_url,
        Some(&api.internal_url),
        Some(admin_key),
        &[
            "--json",
            "admin",
            "ingress",
            "cert-store",
            "--cert-file",
            cert_path.to_str().unwrap(),
            "--key-file",
            key_path.to_str().unwrap(),
            "--hostname",
            host,
        ],
    );
    assert!(
        r_store.status.success(),
        "cert-store failed: {}",
        String::from_utf8_lossy(&r_store.stderr)
    );
    assert_no_key_leak(&r_store, "live cert-store");
    let v_store = parse_json(std::str::from_utf8(&r_store.stdout).unwrap().trim()).unwrap();
    let live_cert_id = v_store
        .get("cert_id")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned();
    assert!(live_cert_id.starts_with("cert-"));

    let r_list = run_cli_with_internal(
        &api.http_url,
        Some(&api.internal_url),
        Some(admin_key),
        &["--json", "admin", "ingress", "cert-list"],
    );
    assert!(r_list.status.success());
    assert_no_key_leak(&r_list, "live cert-list");

    let r_get = run_cli_with_internal(
        &api.http_url,
        Some(&api.internal_url),
        Some(admin_key),
        &["--json", "admin", "ingress", "cert-get", &live_cert_id],
    );
    assert!(r_get.status.success());
    assert_no_key_leak(&r_get, "live cert-get");
    let v_get = parse_json(std::str::from_utf8(&r_get.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        v_get.get("cert_id").and_then(JsonValue::as_str),
        Some(live_cert_id.as_str())
    );

    // Wildcard cert stored via `--wildcard` on internal listener and queried via `--wildcard`.
    let r_store_wc = run_cli_with_internal(
        &api.http_url,
        Some(&api.internal_url),
        Some(admin_key),
        &[
            "--json",
            "admin",
            "ingress",
            "cert-store",
            "--cert-file",
            cert_path.to_str().unwrap(),
            "--key-file",
            key_path.to_str().unwrap(),
            "--wildcard",
        ],
    );
    assert!(
        r_store_wc.status.success(),
        "live wildcard cert-store failed: {}",
        String::from_utf8_lossy(&r_store_wc.stderr)
    );
    assert_no_key_leak(&r_store_wc, "live wildcard cert-store");
    let v_wc_store = parse_json(std::str::from_utf8(&r_store_wc.stdout).unwrap().trim()).unwrap();
    let live_wc_id = v_wc_store
        .get("cert_id")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned();
    assert!(live_wc_id.starts_with("cert-"));

    let r_list_wc = run_cli_with_internal(
        &api.http_url,
        Some(&api.internal_url),
        Some(admin_key),
        &["--json", "admin", "ingress", "cert-list", "--wildcard"],
    );
    assert!(
        r_list_wc.status.success(),
        "live cert-list --wildcard failed: {}",
        String::from_utf8_lossy(&r_list_wc.stderr)
    );
    assert_no_key_leak(&r_list_wc, "live cert-list --wildcard");
    let v_list_wc = parse_json(std::str::from_utf8(&r_list_wc.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        v_list_wc.get("tenant_id").and_then(JsonValue::as_u64),
        Some(0)
    );
    let wc_certs = v_list_wc
        .get("certificates")
        .and_then(JsonValue::as_array)
        .expect("live wildcard certificates array");
    assert!(
        wc_certs
            .iter()
            .any(
                |c| c.get("cert_id").and_then(JsonValue::as_str) == Some(live_wc_id.as_str())
                    && c.get("is_wildcard").and_then(JsonValue::as_bool) == Some(true)
            ),
        "expected wildcard cert {live_wc_id} in live --wildcard listing: {wc_certs:?}"
    );

    let r_get_wc = run_cli_with_internal(
        &api.http_url,
        Some(&api.internal_url),
        Some(admin_key),
        &[
            "--json",
            "admin",
            "ingress",
            "cert-get",
            &live_wc_id,
            "--wildcard",
        ],
    );
    assert!(
        r_get_wc.status.success(),
        "live cert-get --wildcard failed: {}",
        String::from_utf8_lossy(&r_get_wc.stderr)
    );
    assert_no_key_leak(&r_get_wc, "live cert-get --wildcard");
    let v_get_wc = parse_json(std::str::from_utf8(&r_get_wc.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        v_get_wc.get("cert_id").and_then(JsonValue::as_str),
        Some(live_wc_id.as_str())
    );
    assert_eq!(
        v_get_wc.get("tenant_id").and_then(JsonValue::as_u64),
        Some(0)
    );
    assert_eq!(
        v_get_wc.get("is_wildcard").and_then(JsonValue::as_bool),
        Some(true)
    );
}
