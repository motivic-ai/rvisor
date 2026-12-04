#![forbid(unsafe_code)]

//! End-to-end live integration tests connecting the `rvisor` CLI to a real
//! `rvisor_infra_svid::enrollment::EnrollmentHttpServer` (`#2969` / `#3100`) and verifying
//! the generated `worker.toml` against `rvisor_worker::load_worker_toml`.

use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::process::Command;
use std::sync::{Arc, RwLock};

use rvisor::fleet::fetch_trust_bundle;
use rvisor::json::{JsonValue, parse_json};
use rvisor_infra_svid::ca::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_ROOT_TTL_SECS, TwoLoopAuthority, now_unix_secs,
};
use rvisor_infra_svid::enrollment::{
    ControlPlaneEndpoints, EnrollmentConfig, EnrollmentHttpConfig, EnrollmentHttpServer,
    JOIN_TOKEN_PREFIX, JoinTokenStore, WorkerEnrollmentService,
};
use rvisor_infra_svid::revocation::RevocationStore;
use rvisor_worker::load_worker_toml;

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

fn start_live_enrollment_server(admin_token: &str) -> (EnrollmentHttpServer, String) {
    let authority = TwoLoopAuthority::new(
        "rvisor.test",
        now_unix_secs(),
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("create TwoLoopAuthority");
    let tokens = Arc::new(JoinTokenStore::new());
    let revocations = Arc::new(RevocationStore::new("rvisor.test"));
    let cfg = EnrollmentConfig::new(
        "us-east-1",
        ControlPlaneEndpoints {
            api_internal_url: "https://api.us-east-1.rvisor.test:8443".to_owned(),
            scheduler_addr: "10.0.0.10:7001".to_owned(),
            edge_addr: Some("10.0.0.11:7002".to_owned()),
            data_addr: Some("10.0.0.12:7003".to_owned()),
            registry_addr: Some("10.0.0.13:7004".to_owned()),
            volume_addr: Some("10.0.0.14:7005".to_owned()),
        },
    );
    let service = Arc::new(WorkerEnrollmentService::new(
        Arc::new(RwLock::new(authority)),
        tokens,
        revocations,
        None,
        cfg,
    ));

    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let server = EnrollmentHttpServer::bind(
        bind_addr,
        None,
        service,
        EnrollmentHttpConfig::default().with_admin_bearer_token(admin_token),
    )
    .expect("bind EnrollmentHttpServer on ephemeral port");
    let url = format!("http://{}", server.plain_addr());
    (server, url)
}

#[test]
fn live_svid_join_token_mint_worker_enroll_and_onboard_ssh_plan() {
    let admin_secret = "rvisor-admin-bearer-secret-2969";
    let (_server, enroll_url) = start_live_enrollment_server(admin_secret);

    // 1. Unauthorized join-token minting is rejected cleanly without leaking secrets.
    let unauth = Command::new(rvisor_bin())
        .args([
            "admin",
            "join-token",
            "create",
            "--enroll-url",
            &enroll_url,
            "--admin-token",
            "wrong-bearer-secret",
            "--region",
            "us-east-1",
            "--max-uses",
            "1",
        ])
        .output()
        .expect("run rvisor admin join-token create (unauth)");
    assert!(
        !unauth.status.success(),
        "expected unauthorized join-token mint to fail"
    );
    let unauth_out = String::from_utf8_lossy(&unauth.stdout);
    let unauth_err = String::from_utf8_lossy(&unauth.stderr);
    assert!(!unauth_out.contains("wrong-bearer-secret"));
    assert!(!unauth_err.contains("wrong-bearer-secret"));

    // 2. Authorized join-token minting returns a single-use region-pinned rvj_* token.
    let mint = Command::new(rvisor_bin())
        .args([
            "--json",
            "admin",
            "join-token",
            "create",
            "--enroll-url",
            &enroll_url,
            "--admin-token",
            admin_secret,
            "--region",
            "us-east-1",
            "--max-uses",
            "1",
            "--ttl-secs",
            "300",
        ])
        .output()
        .expect("run rvisor admin join-token create");
    assert!(
        mint.status.success(),
        "mint failed: stdout={} stderr={}",
        String::from_utf8_lossy(&mint.stdout),
        String::from_utf8_lossy(&mint.stderr)
    );
    let mint_stdout = String::from_utf8(mint.stdout).expect("utf-8 mint stdout");
    let mint_stderr = String::from_utf8_lossy(&mint.stderr);
    assert!(!mint_stdout.contains(admin_secret));
    assert!(!mint_stderr.contains(admin_secret));

    let mint_json = parse_json(mint_stdout.trim()).expect("parse mint json");
    let join_token = mint_json
        .get("token")
        .and_then(JsonValue::as_str)
        .expect("mint json `token`")
        .to_owned();
    assert!(
        join_token.starts_with(JOIN_TOKEN_PREFIX),
        "unexpected join token prefix: {join_token}"
    );
    assert_eq!(
        mint_json.get("region").and_then(JsonValue::as_str),
        Some("us-east-1")
    );
    assert_eq!(
        mint_json.get("max_uses").and_then(JsonValue::as_u64),
        Some(1)
    );

    // 3. Live `rvisor worker join --enroll-url ... --output-dir <tempdir> --json` enrolls and writes
    //    mode-0600 SVID key + #3100-compliant worker.toml.
    let out_dir = tempfile::tempdir().expect("create fresh tempdir");
    let join = Command::new(rvisor_bin())
        .args([
            "--json",
            "worker",
            "join",
            "--enroll-url",
            &enroll_url,
            "--join-token",
            &join_token,
            "--region",
            "us-east-1",
            "--az",
            "us-east-1a",
            "--output-dir",
            out_dir.path().to_str().expect("tempdir utf-8"),
        ])
        .output()
        .expect("run rvisor worker join");
    assert!(
        join.status.success(),
        "worker join failed: stdout={} stderr={}",
        String::from_utf8_lossy(&join.stdout),
        String::from_utf8_lossy(&join.stderr)
    );
    let join_stdout = String::from_utf8(join.stdout).expect("utf-8 join stdout");
    let join_stderr = String::from_utf8_lossy(&join.stderr);
    // Private key material must never be printed to stdout/stderr.
    assert!(!join_stdout.contains("BEGIN PRIVATE KEY"));
    assert!(!join_stderr.contains("BEGIN PRIVATE KEY"));

    let join_json = parse_json(join_stdout.trim()).expect("parse join json");
    let worker_id = join_json
        .get("worker_id")
        .and_then(JsonValue::as_str)
        .expect("join json `worker_id`");
    let spiffe_uri = join_json
        .get("spiffe_uri")
        .and_then(JsonValue::as_str)
        .expect("join json `spiffe_uri`");
    let expires_at = join_json
        .get("expires_at_unix_secs")
        .and_then(JsonValue::as_u64)
        .expect("join json `expires_at_unix_secs`");
    assert!(worker_id.starts_with("worker-"));
    assert_eq!(
        spiffe_uri,
        format!("spiffe://rvisor.test/region/us-east-1/worker/{worker_id}")
    );
    assert!(expires_at > 0);

    let cert_path = out_dir.path().join("svid/cert.pem");
    let key_path = out_dir.path().join("svid/key.pem");
    let bundle_path = out_dir.path().join("svid/trust-bundle.pem");
    let config_path = out_dir.path().join("worker.toml");

    assert!(cert_path.exists());
    assert!(key_path.exists());
    assert!(bundle_path.exists());
    assert!(config_path.exists());

    let cert_pem = fs::read_to_string(&cert_path).expect("read cert.pem");
    let key_pem = fs::read_to_string(&key_path).expect("read key.pem");
    let bundle_pem = fs::read_to_string(&bundle_path).expect("read trust-bundle.pem");
    assert!(cert_pem.contains("BEGIN CERTIFICATE"));
    assert!(key_pem.contains("BEGIN PRIVATE KEY"));
    assert!(bundle_pem.contains("BEGIN CERTIFICATE"));

    let fetched_bundle = fetch_trust_bundle(&enroll_url).expect("GET /v1/trust-bundle");
    assert_eq!(bundle_pem, fetched_bundle);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&key_path)
            .expect("stat key.pem")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "svid/key.pem must have 0600 permissions");
    }

    // Verify `rvisor-worker`'s own #3100 TOML loader parses the written `worker.toml` cleanly.
    let worker_cfg = load_worker_toml(&config_path).expect("rvisor-worker load_worker_toml");
    assert_eq!(worker_cfg.region.as_deref(), Some("us-east-1"));
    assert_eq!(worker_cfg.az.as_deref(), Some("us-east-1a"));
    assert_eq!(worker_cfg.spot, Some(false));
    assert_eq!(
        worker_cfg.control_plane.api_internal_url.as_deref(),
        Some("https://api.us-east-1.rvisor.test:8443")
    );
    assert_eq!(
        worker_cfg.control_plane.scheduler_addr.as_deref(),
        Some("10.0.0.10:7001")
    );
    assert_eq!(
        worker_cfg.control_plane.edge_addr.as_deref(),
        Some("10.0.0.11:7002")
    );
    assert_eq!(worker_cfg.svid.cert_path, Some(cert_path));
    assert_eq!(worker_cfg.svid.key_path, Some(key_path));
    assert_eq!(worker_cfg.svid.trust_bundle_path, Some(bundle_path));
    assert_eq!(worker_cfg.svid.trust_domain.as_deref(), Some("rvisor.test"));
    assert_eq!(worker_cfg.worker.identity.as_deref(), Some(worker_id));
    assert_eq!(
        worker_cfg.worker.trust_domain.as_deref(),
        Some("rvisor.test")
    );

    // 4. Re-using the single-use join token fails cleanly (exhausted).
    let replay_dir = tempfile::tempdir().expect("create replay tempdir");
    let replay = Command::new(rvisor_bin())
        .args([
            "worker",
            "join",
            "--enroll-url",
            &enroll_url,
            "--join-token",
            &join_token,
            "--region",
            "us-east-1",
            "--output-dir",
            replay_dir.path().to_str().expect("replay dir utf-8"),
        ])
        .output()
        .expect("run replay worker join");
    assert!(
        !replay.status.success(),
        "re-using a single-use join token must fail"
    );
    assert!(!replay_dir.path().join("worker.toml").exists());

    // 5. `rvisor admin fleet onboard-ssh --enroll-url ... --admin-token ... --dry-run` plans
    //    cleanly without leaking secrets.
    let onboard = Command::new(rvisor_bin())
        .args([
            "--json",
            "admin",
            "fleet",
            "onboard-ssh",
            "ubuntu@10.0.1.50",
            "--region",
            "us-east-1",
            "--enroll-url",
            &enroll_url,
            "--admin-token",
            admin_secret,
            "--dry-run",
        ])
        .output()
        .expect("run rvisor admin fleet onboard-ssh --dry-run");
    assert!(
        onboard.status.success(),
        "onboard-ssh dry-run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&onboard.stdout),
        String::from_utf8_lossy(&onboard.stderr)
    );
    let onboard_stdout = String::from_utf8(onboard.stdout).expect("utf-8 onboard stdout");
    let onboard_stderr = String::from_utf8_lossy(&onboard.stderr);
    assert!(!onboard_stdout.contains(admin_secret));
    assert!(!onboard_stderr.contains(admin_secret));

    let onboard_json = parse_json(onboard_stdout.trim()).expect("parse onboard json");
    assert_eq!(
        onboard_json.get("dry_run").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        onboard_json
            .get("mint_join_token")
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        onboard_json.get("enroll_url").and_then(JsonValue::as_str),
        Some(enroll_url.as_str())
    );
    let remote_cmd = onboard_json
        .get("remote_join_cmd")
        .and_then(JsonValue::as_str)
        .expect("remote_join_cmd");
    assert!(remote_cmd.contains("--enroll-url"));
    assert!(remote_cmd.contains("--join-token-stdin"));
}
