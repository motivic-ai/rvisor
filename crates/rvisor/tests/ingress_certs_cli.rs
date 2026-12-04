#![forbid(unsafe_code)]

//! CLI integration tests for `rvisor ingress acme-set|acme-get|cert-store|cert-list|cert-get`
//! against both the in-process simulator (`SimServer`) and (when built) live `rvisor-infra-api`.

use rvisor::json::{JsonValue, parse_json};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use rvisor::sim::{SimConfig, SimServer};

const SAMPLE_CERT_PEM: &str =
    "-----BEGIN CERTIFICATE-----\nMIIBCLICERTDATA\n-----END CERTIFICATE-----\n";
const SECRET_KEY_SENTINEL: &str = "CLI_SUPER_SECRET_PRIVATE_KEY_DO_NOT_LEAK_42";
const SAMPLE_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----\nCLI_SUPER_SECRET_PRIVATE_KEY_DO_NOT_LEAK_42\n-----END PRIVATE KEY-----\n";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rvisor-cli-ingress-certs-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

fn run_cli(url: &str, api_key: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = Command::new(rvisor_bin());
    cmd.env_remove("RVISOR_API_URL")
        .env_remove("RVISOR_GATEWAY_URL")
        .env_remove("RVISOR_PLATFORM_GATEWAY_URL")
        .env_remove("RVISOR_API_KEY")
        .env_remove("RVISOR_RPC_URL")
        .arg("--url")
        .arg(url);
    if let Some(key) = api_key {
        cmd.arg("--api-key").arg(key);
    }
    cmd.args(args);
    cmd.output().expect("execute rvisor CLI")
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

    let dir = TempDir::new("sim");
    let cert_path = dir.0.join("cert.pem");
    let key_path = dir.0.join("key.pem");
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

    // 2. cert-store via --cert-file / --key-file (JSON).
    let r_store = run_cli(
        &url,
        key,
        &[
            "--json",
            "admin",
            "ingress",
            "cert-store",
            "77",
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
    assert_eq!(v_store.get("cert_id").and_then(JsonValue::as_u64), Some(77));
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
        certs[0].get("cert_id").and_then(JsonValue::as_u64),
        Some(77)
    );

    let r_list_text = run_cli(&url, key, &["admin", "ingress", "cert-list"]);
    assert!(r_list_text.status.success());
    assert_no_key_leak(&r_list_text, "cert-list human");
    let s_list = String::from_utf8_lossy(&r_list_text.stdout);
    assert!(s_list.contains("cert_id=77"));

    // 4. cert-get (human & JSON).
    let r_get_cert = run_cli(&url, key, &["admin", "ingress", "cert-get", "77"]);
    assert!(r_get_cert.status.success());
    assert_no_key_leak(&r_get_cert, "cert-get human");
    let s_cert = String::from_utf8_lossy(&r_get_cert.stdout);
    assert!(s_cert.contains("cert_id: 77"));
    assert!(s_cert.contains("hostname: cli.example.com"));

    // 4b. Wildcard cert stored under tenant 0 (`PLATFORM_WILDCARD_TENANT_ID`) and queried via `--tenant 0`.
    let r_store_wc = run_cli(
        &url,
        key,
        &[
            "--json",
            "admin",
            "ingress",
            "cert-store",
            "88",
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
    assert_eq!(v_wc.get("cert_id").and_then(JsonValue::as_u64), Some(88));
    assert_eq!(v_wc.get("tenant_id").and_then(JsonValue::as_u64), Some(0));
    assert_eq!(
        v_wc.get("is_wildcard").and_then(JsonValue::as_bool),
        Some(true)
    );

    let r_list_wc = run_cli(
        &url,
        key,
        &["--json", "admin", "ingress", "cert-list", "--tenant", "0"],
    );
    assert!(
        r_list_wc.status.success(),
        "cert-list --tenant 0 failed: {}",
        String::from_utf8_lossy(&r_list_wc.stderr)
    );
    assert_no_key_leak(&r_list_wc, "cert-list --tenant 0");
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
        wc_certs[0].get("cert_id").and_then(JsonValue::as_u64),
        Some(88)
    );

    let r_get_wc = run_cli(
        &url,
        key,
        &[
            "--json", "admin", "ingress", "cert-get", "88", "--tenant", "0",
        ],
    );
    assert!(
        r_get_wc.status.success(),
        "cert-get 88 --tenant 0 failed: {}",
        String::from_utf8_lossy(&r_get_wc.stderr)
    );
    assert_no_key_leak(&r_get_wc, "cert-get 88 --tenant 0");
    let v_get_wc = parse_json(std::str::from_utf8(&r_get_wc.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        v_get_wc.get("cert_id").and_then(JsonValue::as_u64),
        Some(88)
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
        &[
            "admin",
            "ingress",
            "cert-store",
            "78",
            "--cert-file",
            cert_path_s,
        ],
    );
    assert_eq!(r_missing_key.status.code(), Some(2));

    let r_both_certs = run_cli(
        &url,
        key,
        &[
            "admin",
            "ingress",
            "cert-store",
            "78",
            "--cert-file",
            cert_path_s,
            "--cert-pem",
            SAMPLE_CERT_PEM,
            "--key-file",
            key_path_s,
        ],
    );
    assert_eq!(r_both_certs.status.code(), Some(2));

    let r_zero_id = run_cli(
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
    assert!(!r_zero_id.status.success());
    assert_no_key_leak(&r_zero_id, "cert-store zero id error");
}

struct LiveApi {
    child: Child,
    http_url: String,
    _dir: TempDir,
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
    let dir = TempDir::new("live");
    let admin_key = "rvk_cli_live_ingress_certs_admin";
    let mut cmd = Command::new(bin);
    cmd.args(["--listen", "127.0.0.1:0"])
        .arg("--state-dir")
        .arg(dir.0.join("state"))
        .args(["--api-key", admin_key, "--ready-timeout-ms", "200"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut api = LiveApi {
        child: cmd.spawn().expect("spawn rvisor-infra-api"),
        http_url: String::new(),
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
    loop {
        let line = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("rvisor-infra-api did not report listening address");
        if let Some(addr) = line.strip_prefix("listening=") {
            api.http_url = format!("http://{addr}");
            break;
        }
    }

    let cert_path = api._dir.0.join("cert.pem");
    let key_path = api._dir.0.join("key.pem");
    fs::write(&cert_path, SAMPLE_CERT_PEM).unwrap();
    fs::write(&key_path, SAMPLE_KEY_PEM).unwrap();

    let host = "cli-live.example.com";
    let r_reg = run_cli(
        &api.http_url,
        Some(admin_key),
        &["--json", "admin", "ingress", "domain-register", host],
    );
    assert!(r_reg.status.success());
    let v_reg = parse_json(std::str::from_utf8(&r_reg.stdout).unwrap().trim()).unwrap();
    let txt_token = v_reg
        .get("txt_token")
        .and_then(JsonValue::as_str)
        .expect("txt_token");

    let r_acme_set = run_cli(
        &api.http_url,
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

    let r_acme_get = run_cli(
        &api.http_url,
        Some(admin_key),
        &["--json", "admin", "ingress", "acme-get", host, "live_tok"],
    );
    assert!(r_acme_get.status.success());
    let v_acme = parse_json(std::str::from_utf8(&r_acme_get.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        v_acme.get("key_authorization").and_then(JsonValue::as_str),
        Some("live_tok.auth")
    );

    let r_ver = run_cli(
        &api.http_url,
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

    let r_store = run_cli(
        &api.http_url,
        Some(admin_key),
        &[
            "--json",
            "admin",
            "ingress",
            "cert-store",
            "501",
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

    let r_list = run_cli(
        &api.http_url,
        Some(admin_key),
        &["--json", "admin", "ingress", "cert-list"],
    );
    assert!(r_list.status.success());
    assert_no_key_leak(&r_list, "live cert-list");

    let r_get = run_cli(
        &api.http_url,
        Some(admin_key),
        &["--json", "admin", "ingress", "cert-get", "501"],
    );
    assert!(r_get.status.success());
    assert_no_key_leak(&r_get, "live cert-get");
    let v_get = parse_json(std::str::from_utf8(&r_get.stdout).unwrap().trim()).unwrap();
    assert_eq!(v_get.get("cert_id").and_then(JsonValue::as_u64), Some(501));

    // Wildcard cert stored under tenant 0 (`PLATFORM_WILDCARD_TENANT_ID`) and queried via `--tenant 0`.
    let r_store_wc = run_cli(
        &api.http_url,
        Some(admin_key),
        &[
            "--json",
            "admin",
            "ingress",
            "cert-store",
            "502",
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

    let r_list_wc = run_cli(
        &api.http_url,
        Some(admin_key),
        &["--json", "admin", "ingress", "cert-list", "--tenant", "0"],
    );
    assert!(
        r_list_wc.status.success(),
        "live cert-list --tenant 0 failed: {}",
        String::from_utf8_lossy(&r_list_wc.stderr)
    );
    assert_no_key_leak(&r_list_wc, "live cert-list --tenant 0");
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
        wc_certs.iter().any(
            |c| c.get("cert_id").and_then(JsonValue::as_u64) == Some(502)
                && c.get("is_wildcard").and_then(JsonValue::as_bool) == Some(true)
        ),
        "expected wildcard cert 502 in live --tenant 0 listing: {wc_certs:?}"
    );

    let r_get_wc = run_cli(
        &api.http_url,
        Some(admin_key),
        &[
            "--json", "admin", "ingress", "cert-get", "502", "--tenant", "0",
        ],
    );
    assert!(
        r_get_wc.status.success(),
        "live cert-get 502 --tenant 0 failed: {}",
        String::from_utf8_lossy(&r_get_wc.stderr)
    );
    assert_no_key_leak(&r_get_wc, "live cert-get 502 --tenant 0");
    let v_get_wc = parse_json(std::str::from_utf8(&r_get_wc.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        v_get_wc.get("cert_id").and_then(JsonValue::as_u64),
        Some(502)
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
