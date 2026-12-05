#![forbid(unsafe_code)]

//! Wave 3B Deliverable D5 Option B integration tests:
//! sealed `SpawnItem::sealed_secrets` + switch-hosted MITM egress proxy admin RPC.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use rvisor_infra_svid::{
    SEALED_SCOPE_HEADERS, SEALED_SECRETS_KEY_LEN, SealedEgressSecret, SpawnSecretsAad,
    SpawnSecretsBundle, seal_spawn_secrets,
};
use rvisor_protocol::{
    Attempt, BlobId, GpuKind, JobId, JobLimits, JobRuntime, PlacementEpoch, ProjectId,
    RefusalReason, SpawnItem, SpawnMode, SpawnSource,
};
use rvisor_worker::{
    EgressSecretProxyHook, JobLifecycleHook, SealedSpawnSecretsError, parse_switch_ready_line,
    prepare_sealed_spawn_secrets, validate_sealed_spawn_secrets,
};
use rvisor_worker_switch::egress_proxy::{
    DEFAULT_EGRESS_PROXY_GATEWAY_IP, EgressProxyAdminClient, EgressProxyAdminServer,
    EgressProxyConfig, EgressProxyServer, PLACEHOLDER_PREFIX, PROXY_AUTH_USERNAME,
};

struct LiveSwitchAdmin {
    // Drop order matters: `_admin` must shut down (connecting to its Unix socket
    // to wake `accept()`) BEFORE `_proxy` and `_tmp` removes the socket directory.
    _admin: EgressProxyAdminServer,
    _proxy: Arc<EgressProxyServer>,
    client: EgressProxyAdminClient,
    gateway_addr: SocketAddr,
    ca_stage_root: PathBuf,
    _tmp: tempfile::TempDir,
}

impl LiveSwitchAdmin {
    fn start() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = EgressProxyConfig {
            listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            worker_threads: 1,
            ..EgressProxyConfig::default()
        };
        let proxy = Arc::new(EgressProxyServer::start(cfg).expect("start egress proxy"));
        let sock_path = tmp.path().join("egress-admin.sock");
        let admin = EgressProxyAdminServer::start(
            &sock_path,
            Arc::clone(&proxy),
            DEFAULT_EGRESS_PROXY_GATEWAY_IP,
        )
        .expect("start egress proxy admin server");
        let gateway_addr = admin.gateway_addr();
        let client = EgressProxyAdminClient::connect(&sock_path);
        let ca_stage_root = tmp.path().join("ca-stage");
        Self {
            _tmp: tmp,
            _proxy: proxy,
            _admin: admin,
            client,
            gateway_addr,
            ca_stage_root,
        }
    }

    fn hook(&self) -> EgressSecretProxyHook {
        EgressSecretProxyHook::with_switch_admin(
            self.client.clone(),
            self.gateway_addr,
            &self.ca_stage_root,
        )
    }
}

fn make_spawn_item(
    job_id: JobId,
    tenant_id: ProjectId,
    attempt: u32,
    epoch: u64,
    sealed_secrets: Vec<u8>,
) -> SpawnItem {
    SpawnItem {
        gpu_count: 0,
        gpu_kind: GpuKind::ANY,
        request_id: [0x11; 16],
        job_id,
        attempt: Attempt(attempt),
        epoch: PlacementEpoch(epoch),
        source: SpawnSource::ColdBoot { spec: BlobId::ZERO },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Warden,
        limits: JobLimits {
            cpu_millis: 500,
            memory_mib: 256,
        },
        deadline_unix_ms: 9_999_999_999_999,
        tenant_id,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets,
        vivid_cpu_tag: None,
    }
}

fn env_map(env: &[(String, String)]) -> HashMap<&str, &str> {
    env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

/// Test 1: No-secrets `SpawnItem` -> zero admin RPCs, zero CA staging.
#[test]
fn no_secrets_spawn_item_has_zero_admin_rpcs_and_zero_ca_staging() {
    let live = LiveSwitchAdmin::start();
    let hook = live.hook();
    let item = make_spawn_item(JobId::new(1, 10), 42, 1, 1, Vec::new());

    // Works even with no seal key configured.
    validate_sealed_spawn_secrets(&item, None, false).expect("empty sealed_secrets validates");
    let prepared =
        prepare_sealed_spawn_secrets(&item, None, Some(&hook)).expect("prepare empty secrets");
    assert!(prepared.is_none());
    assert_eq!(hook.tracked_count(), 0);
    assert_eq!(live.client.stats().expect("stats").registered_sandboxes, 0);
    assert!(
        !live.ca_stage_root.exists(),
        "CA stage directory must not be created when no secrets are configured"
    );
}

/// Test 2: `env_secrets`-only sealed `SpawnItem` -> unseals & injects direct env vars,
/// zero admin RPCs (`registered_sandboxes == 0`), zero CA staging, `Debug` redacted.
#[test]
fn env_secrets_only_sealed_item_skips_admin_rpcs_and_ca_staging() {
    let live = LiveSwitchAdmin::start();
    let hook = live.hook();
    let key = [0x33u8; SEALED_SECRETS_KEY_LEN];
    let job_id = JobId::new(1, 20);
    let tenant_id = 77;
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(2);

    let db_secret = "postgres://svc:ultra-secret-password-9911@db.internal/app";
    let bundle = SpawnSecretsBundle {
        env_secrets: vec![("DATABASE_URL".to_owned(), db_secret.to_owned())],
        egress_secrets: Vec::new(),
    };
    let aad = SpawnSecretsAad {
        job_id,
        tenant_id,
        attempt,
        epoch,
    };
    let sealed = seal_spawn_secrets(&key, &aad, &bundle).expect("seal env bundle");
    let item = make_spawn_item(job_id, tenant_id, attempt.0, epoch.0, sealed);

    // SpawnItem Debug must never print raw ciphertext bytes or secret values.
    let item_dbg = format!("{item:?}");
    assert!(item_dbg.contains("sealed_secrets_len:"));
    assert!(!item_dbg.contains(db_secret));

    // Also validates even when no egress proxy backend exists (Option B zero-tax for DirectEnv).
    validate_sealed_spawn_secrets(&item, Some(&key), false).expect("env-only validates");

    let prepared = prepare_sealed_spawn_secrets(&item, Some(&key), Some(&hook))
        .expect("prepare env-only sealed secrets")
        .expect("Some(PreparedSandboxEgress)");
    assert!(!prepared.proxy_registered);
    assert!(prepared.ca_pem_host_path.is_none());
    assert_eq!(
        prepared.guest_env,
        vec![("DATABASE_URL".to_owned(), db_secret.to_owned())]
    );
    assert_eq!(hook.tracked_count(), 0);
    assert_eq!(live.client.stats().expect("stats").registered_sandboxes, 0);
    assert!(
        !live.ca_stage_root.exists(),
        "CA stage directory must not be created for env_secrets-only spawn"
    );

    let prepared_dbg = format!("{prepared:?}");
    assert!(
        !prepared_dbg.contains(db_secret),
        "PreparedSandboxEgress Debug leaked secret: {prepared_dbg}"
    );
    assert!(prepared_dbg.contains("<redacted>"));
}

/// Test 3: `egress_secrets` sealed `SpawnItem` against a live `EgressProxyAdminServer` over a
/// temp Unix socket -> registers rules over Unix socket (`registered_sandboxes == 1`), stages
/// CA PEM (`0o600`), injects placeholders + `HTTPS_PROXY` + `SSL_CERT_FILE`, and unregisters +
/// deletes CA PEM on exit (`registered_sandboxes == 0`).
#[test]
fn egress_secrets_sealed_item_registers_stages_ca_and_cleans_up_on_exit() {
    let live = LiveSwitchAdmin::start();
    let hook = live.hook();
    let key = [0x77u8; SEALED_SECRETS_KEY_LEN];
    let job_id = JobId::new(2, 30);
    let tenant_id = 88;
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(5);

    let api_secret = "sk-live-option-b-egress-secret-abcdef123456";
    let direct_secret = "direct-token-alongside-egress-654321";
    let bundle = SpawnSecretsBundle {
        env_secrets: vec![("DIRECT_TOKEN".to_owned(), direct_secret.to_owned())],
        egress_secrets: vec![SealedEgressSecret {
            env_name: "OPENAI_API_KEY".to_owned(),
            value: api_secret.to_owned(),
            allow_hosts: vec!["api.openai.com".to_owned()],
            scope: SEALED_SCOPE_HEADERS,
        }],
    };
    let aad = SpawnSecretsAad {
        job_id,
        tenant_id,
        attempt,
        epoch,
    };
    let sealed = seal_spawn_secrets(&key, &aad, &bundle).expect("seal egress bundle");
    let item = make_spawn_item(job_id, tenant_id, attempt.0, epoch.0, sealed);

    validate_sealed_spawn_secrets(&item, Some(&key), true).expect("egress validates");
    let prepared = prepare_sealed_spawn_secrets(&item, Some(&key), Some(&hook))
        .expect("prepare egress sealed secrets")
        .expect("Some(PreparedSandboxEgress)");

    assert!(prepared.proxy_registered);
    assert_eq!(hook.tracked_count(), 1);
    assert_eq!(live.client.stats().expect("stats").registered_sandboxes, 1);

    let ca_path = prepared
        .ca_pem_host_path
        .as_ref()
        .expect("staged CA PEM host path");
    assert!(ca_path.exists(), "staged CA PEM must exist on disk");
    let dir_mode = fs::metadata(&live.ca_stage_root)
        .expect("stat ca stage root")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "CA stage root must have mode 0o700");
    let mode = fs::metadata(ca_path)
        .expect("stat staged CA")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o644, "staged public CA PEM must have mode 0o644");
    let ca_pem = fs::read_to_string(ca_path).expect("read staged CA PEM");
    assert!(ca_pem.contains("-----BEGIN CERTIFICATE-----"));
    assert!(ca_pem.contains("-----END CERTIFICATE-----"));

    let map = env_map(&prepared.guest_env);
    let placeholder = *map.get("OPENAI_API_KEY").expect("OPENAI_API_KEY");
    assert!(placeholder.starts_with(PLACEHOLDER_PREFIX));
    assert_ne!(placeholder, api_secret);
    assert_eq!(map.get("DIRECT_TOKEN"), Some(&direct_secret));

    let https_proxy = *map.get("HTTPS_PROXY").expect("HTTPS_PROXY");
    assert!(https_proxy.starts_with(&format!("http://{PROXY_AUTH_USERNAME}:")));
    assert!(https_proxy.ends_with(&format!("@{}", live.gateway_addr)));
    assert_eq!(map.get("HTTP_PROXY"), Some(&https_proxy));
    assert_eq!(
        map.get("SSL_CERT_FILE"),
        Some(&prepared.guest_ca_path.as_str())
    );
    assert_eq!(
        map.get("REQUESTS_CA_BUNDLE"),
        Some(&prepared.guest_ca_path.as_str())
    );
    assert_eq!(
        map.get("NODE_EXTRA_CA_CERTS"),
        Some(&prepared.guest_ca_path.as_str())
    );

    // Real egress secret must never appear in guest env or Debug output.
    for (_, v) in &prepared.guest_env {
        assert!(!v.contains(api_secret));
    }
    let dbg = format!("{prepared:?}");
    assert!(!dbg.contains(api_secret));
    assert!(!dbg.contains(direct_secret));

    // Exit commit unregisters sandbox over Unix socket and deletes CA PEM.
    hook.on_exit_committed(job_id, attempt.0, epoch);
    assert_eq!(hook.tracked_count(), 0);
    assert_eq!(live.client.stats().expect("stats").registered_sandboxes, 0);
    assert!(
        !ca_path.exists(),
        "staged CA PEM must be deleted on exit commit"
    );
}

/// Test 4: Fail-closed security checks: tampered ciphertext, mismatched `job_id`/`tenant_id`/
/// `epoch` AAD, missing seal key, and `egress_secrets` without an admin socket all fail closed
/// without leaking secret values!
#[test]
fn fail_closed_security_checks_never_leak_secrets() {
    let live = LiveSwitchAdmin::start();
    let hook = live.hook();
    let key = [0x99u8; SEALED_SECRETS_KEY_LEN];
    let job_id = JobId::new(3, 40);
    let tenant_id = 55;
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(4);

    let secret_val = "sk-live-fail-closed-never-leak-me-000111222";
    let bundle = SpawnSecretsBundle {
        env_secrets: Vec::new(),
        egress_secrets: vec![SealedEgressSecret {
            env_name: "STRIPE_API_KEY".to_owned(),
            value: secret_val.to_owned(),
            allow_hosts: vec!["api.stripe.com".to_owned()],
            scope: SEALED_SCOPE_HEADERS,
        }],
    };
    let aad = SpawnSecretsAad {
        job_id,
        tenant_id,
        attempt,
        epoch,
    };
    let sealed = seal_spawn_secrets(&key, &aad, &bundle).expect("seal");
    let valid_item = make_spawn_item(job_id, tenant_id, attempt.0, epoch.0, sealed.clone());

    // 4a. Missing seal key fails closed.
    let err = prepare_sealed_spawn_secrets(&valid_item, None, Some(&hook))
        .expect_err("missing seal key must fail closed");
    assert!(matches!(err, SealedSpawnSecretsError::MissingSealKey));
    assert_eq!(err.refusal_reason(), RefusalReason::InvalidSpec);
    assert!(!err.to_string().contains(secret_val));

    // 4b. Tampered ciphertext fails closed.
    let mut tampered = sealed.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 0xFF;
    let tampered_item = make_spawn_item(job_id, tenant_id, attempt.0, epoch.0, tampered);
    let err = prepare_sealed_spawn_secrets(&tampered_item, Some(&key), Some(&hook))
        .expect_err("tampered ciphertext must fail closed");
    assert!(matches!(err, SealedSpawnSecretsError::Unseal(_)));
    assert_eq!(err.refusal_reason(), RefusalReason::InvalidSpec);
    assert!(!err.to_string().contains(secret_val));

    // 4c. Mismatched job_id, tenant_id, and epoch AAD fail closed.
    let wrong_items = [
        make_spawn_item(
            JobId::new(3, 41),
            tenant_id,
            attempt.0,
            epoch.0,
            sealed.clone(),
        ),
        make_spawn_item(job_id, tenant_id + 1, attempt.0, epoch.0, sealed.clone()),
        make_spawn_item(job_id, tenant_id, attempt.0, epoch.0 + 1, sealed.clone()),
    ];
    for wrong in wrong_items {
        let err = prepare_sealed_spawn_secrets(&wrong, Some(&key), Some(&hook))
            .expect_err("mismatched AAD must fail closed");
        assert!(matches!(err, SealedSpawnSecretsError::Unseal(_)));
        assert_eq!(err.refusal_reason(), RefusalReason::InvalidSpec);
        assert!(!err.to_string().contains(secret_val));
    }

    // 4d. `egress_secrets` without a configured admin backend fails closed.
    let err = prepare_sealed_spawn_secrets(&valid_item, Some(&key), None)
        .expect_err("egress_secrets without admin backend must fail closed");
    assert!(matches!(
        err,
        SealedSpawnSecretsError::MissingEgressProxyBackend
    ));
    assert_eq!(err.refusal_reason(), RefusalReason::InvalidSpec);
    assert!(!err.to_string().contains(secret_val));

    // Nothing was registered on the live admin server during any failed attempt.
    assert_eq!(live.client.stats().expect("stats").registered_sandboxes, 0);
}

#[test]
fn switch_ready_line_parses_egress_proxy_and_admin_tokens() {
    let line = "rvisor-worker-switch ready worker_id=7 region_id=2 tunnel=127.0.0.1:45000 egress_proxy=127.0.0.1:3128 egress_proxy_admin=/run/rvisor/egress-admin.sock";
    let parsed = parse_switch_ready_line(line).expect("parse switch ready line");
    assert_eq!(parsed.worker_id, Some(7));
    assert_eq!(parsed.region_id, Some(2));
    assert_eq!(
        parsed.tunnel_addr,
        Some("127.0.0.1:45000".parse().expect("addr"))
    );
    assert_eq!(
        parsed.egress_proxy_addr,
        Some("127.0.0.1:3128".parse().expect("addr"))
    );
    assert_eq!(
        parsed.egress_proxy_admin_socket,
        Some(PathBuf::from("/run/rvisor/egress-admin.sock"))
    );
}
