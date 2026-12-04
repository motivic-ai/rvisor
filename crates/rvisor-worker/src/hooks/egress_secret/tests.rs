use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::egress_proxy::{
    AllowHostPattern, EgressProxyConfig, EgressProxyServer, PLACEHOLDER_PREFIX,
    PROXY_AUTH_USERNAME, SecretInjectionScope,
};

use crate::hooks::JobLifecycleHook;

use super::{
    DEFAULT_GUEST_CA_BUNDLE_PATH, DEFAULT_NO_PROXY, EgressSecretBinding, EgressSecretHookError,
    EgressSecretProxyHook, build_guest_proxy_env, prepare_sandbox_secrets,
};

fn test_job(seq: u64) -> JobId {
    JobId {
        shard: 1,
        sequence: seq,
    }
}

fn start_test_proxy() -> Arc<EgressProxyServer> {
    let cfg = EgressProxyConfig {
        listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        worker_threads: 1,
        ..EgressProxyConfig::default()
    };
    Arc::new(EgressProxyServer::start(cfg).expect("start test egress proxy"))
}

fn env_map(env: &[(String, String)]) -> HashMap<&str, &str> {
    env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

#[test]
fn proxy_injected_generates_placeholder_and_redacts_debug() {
    let proxy = start_test_proxy();
    let tmp = tempfile::tempdir().expect("tempdir");
    let hook = EgressSecretProxyHook::new(Arc::clone(&proxy), tmp.path().join("ca-stage"));

    let real_secret = "sk-super-secret-live-token-9876543210";
    let binding = EgressSecretBinding::proxy_injected(
        "OPENAI_API_KEY",
        real_secret,
        vec![AllowHostPattern::parse("api.openai.com").expect("valid host")],
        SecretInjectionScope::default(),
    );

    let binding_dbg = format!("{binding:?}");
    assert!(
        !binding_dbg.contains(real_secret),
        "binding Debug leaked secret: {binding_dbg}"
    );
    assert!(binding_dbg.contains("<redacted>"));

    let prepared_secrets =
        prepare_sandbox_secrets(std::slice::from_ref(&binding)).expect("prepare_sandbox_secrets");
    let secrets_dbg = format!("{prepared_secrets:?}");
    assert!(
        !secrets_dbg.contains(real_secret),
        "PreparedSandboxSecrets Debug leaked secret: {secrets_dbg}"
    );
    assert!(secrets_dbg.contains("<redacted>"));

    let prepared = hook
        .prepare_sandbox(test_job(1), 42, 1, PlacementEpoch(1), &[binding])
        .expect("prepare_sandbox");

    assert!(prepared.proxy_registered);
    assert_eq!(hook.tracked_count(), 1);
    assert_eq!(proxy.stats().registered_sandboxes, 1);

    let ca_path = prepared
        .ca_pem_host_path
        .as_ref()
        .expect("CA PEM host path staged");
    assert!(ca_path.exists(), "staged CA PEM must exist on disk");
    let ca_pem = fs::read_to_string(ca_path).expect("read staged CA PEM");
    assert!(ca_pem.contains("-----BEGIN CERTIFICATE-----"));
    assert!(ca_pem.contains("-----END CERTIFICATE-----"));

    let map = env_map(&prepared.guest_env);
    let placeholder = *map.get("OPENAI_API_KEY").expect("OPENAI_API_KEY in env");
    assert!(
        placeholder.starts_with(PLACEHOLDER_PREFIX),
        "expected placeholder prefix, got {placeholder:?}"
    );
    assert_ne!(placeholder, real_secret);

    for (k, v) in &prepared.guest_env {
        assert!(
            !v.contains(real_secret),
            "guest env key {k} leaked real secret value"
        );
    }

    let http_proxy = *map.get("HTTP_PROXY").expect("HTTP_PROXY");
    assert!(http_proxy.starts_with(&format!("http://{PROXY_AUTH_USERNAME}:")));
    assert_eq!(map.get("HTTPS_PROXY"), Some(&http_proxy));
    assert_eq!(map.get("http_proxy"), Some(&http_proxy));
    assert_eq!(map.get("https_proxy"), Some(&http_proxy));
    assert_eq!(
        map.get("SSL_CERT_FILE"),
        Some(&DEFAULT_GUEST_CA_BUNDLE_PATH)
    );
    assert_eq!(
        map.get("REQUESTS_CA_BUNDLE"),
        Some(&DEFAULT_GUEST_CA_BUNDLE_PATH)
    );
    assert_eq!(
        map.get("NODE_EXTRA_CA_CERTS"),
        Some(&DEFAULT_GUEST_CA_BUNDLE_PATH)
    );
    assert_eq!(map.get("NO_PROXY"), Some(&DEFAULT_NO_PROXY));
    assert_eq!(map.get("no_proxy"), Some(&DEFAULT_NO_PROXY));

    // Extract the proxy token from HTTP_PROXY and ensure Debug output never leaks it.
    let token = http_proxy
        .strip_prefix(&format!("http://{PROXY_AUTH_USERNAME}:"))
        .and_then(|rest| rest.split('@').next())
        .expect("extract proxy token");
    assert!(!token.is_empty());

    let prepared_dbg = format!("{prepared:?}");
    assert!(
        !prepared_dbg.contains(real_secret),
        "PreparedSandboxEgress Debug leaked secret: {prepared_dbg}"
    );
    assert!(
        !prepared_dbg.contains(token),
        "PreparedSandboxEgress Debug leaked proxy token: {prepared_dbg}"
    );
    assert!(prepared_dbg.contains("<redacted>"));
}

#[test]
fn direct_env_skips_proxy_registration_and_ca_staging() {
    let proxy = start_test_proxy();
    let tmp = tempfile::tempdir().expect("tempdir");
    let ca_root = tmp.path().join("ca-stage");
    let hook = EgressSecretProxyHook::new(Arc::clone(&proxy), &ca_root);

    let secret_val = "direct-db-password-xyz";
    let bindings = vec![EgressSecretBinding::direct_env("DATABASE_URL", secret_val)];

    let prepared = hook
        .prepare_sandbox(test_job(2), 7, 1, PlacementEpoch(1), &bindings)
        .expect("prepare direct env");

    assert!(!prepared.proxy_registered);
    assert!(prepared.ca_pem_host_path.is_none());
    assert_eq!(hook.tracked_count(), 0);
    assert_eq!(proxy.stats().registered_sandboxes, 0);
    assert!(
        !ca_root.exists(),
        "CA stage dir should not be created when no proxy secrets are bound"
    );

    assert_eq!(
        prepared.guest_env,
        vec![("DATABASE_URL".to_owned(), secret_val.to_owned())]
    );

    let dbg = format!("{prepared:?}");
    assert!(
        !dbg.contains(secret_val),
        "PreparedSandboxEgress Debug leaked direct env secret: {dbg}"
    );
}

#[test]
fn rejects_invalid_duplicate_and_reserved_env_names() {
    let valid_host = vec![AllowHostPattern::parse("api.example.com").expect("valid host")];

    for bad_name in ["", "FOO=BAR", "FOO\0BAR", "FOO\nBAR", "FOO\rBAR"] {
        let err = prepare_sandbox_secrets(&[EgressSecretBinding::direct_env(bad_name, "val")])
            .expect_err("invalid env name must be rejected");
        assert!(
            matches!(err, EgressSecretHookError::InvalidEnvName(_)),
            "expected InvalidEnvName for {bad_name:?}, got {err:?}"
        );
    }

    for reserved in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "http_proxy",
        "https_proxy",
        "NO_PROXY",
        "no_proxy",
        "SSL_CERT_FILE",
        "REQUESTS_CA_BUNDLE",
        "NODE_EXTRA_CA_CERTS",
    ] {
        let err = prepare_sandbox_secrets(&[EgressSecretBinding::direct_env(reserved, "val")])
            .expect_err("reserved proxy/CA env name must be rejected");
        assert!(
            matches!(err, EgressSecretHookError::ReservedEnvName(_)),
            "expected ReservedEnvName for {reserved:?}, got {err:?}"
        );

        let err2 = build_guest_proxy_env(
            "http://rvproxy:tok@127.0.0.1:8080",
            DEFAULT_GUEST_CA_BUNDLE_PATH,
            None,
            &[(reserved.to_owned(), "val".to_owned())],
        )
        .expect_err("build_guest_proxy_env must reject reserved names");
        assert!(matches!(err2, EgressSecretHookError::ReservedEnvName(_)));
    }

    let dup_err = prepare_sandbox_secrets(&[
        EgressSecretBinding::proxy_injected(
            "API_KEY",
            "secret-1",
            valid_host.clone(),
            SecretInjectionScope::default(),
        ),
        EgressSecretBinding::direct_env("API_KEY", "secret-2"),
    ])
    .expect_err("duplicate env name must be rejected");
    assert!(matches!(
        dup_err,
        EgressSecretHookError::DuplicateEnvName(_)
    ));

    let empty_hosts_err = prepare_sandbox_secrets(&[EgressSecretBinding::proxy_injected(
        "API_KEY",
        "secret-1",
        Vec::new(),
        SecretInjectionScope::default(),
    )])
    .expect_err("empty allow_hosts must be rejected");
    assert!(matches!(
        empty_hosts_err,
        EgressSecretHookError::EmptyAllowHosts { .. }
    ));

    let empty_val_err = prepare_sandbox_secrets(&[EgressSecretBinding::proxy_injected(
        "API_KEY",
        "",
        valid_host,
        SecretInjectionScope::default(),
    )])
    .expect_err("empty proxy-injected secret value must be rejected");
    assert!(matches!(
        empty_val_err,
        EgressSecretHookError::EmptySecretValue { .. }
    ));
}

#[test]
fn teardown_fencing_ignores_stale_attempt_and_epoch() {
    let proxy = start_test_proxy();
    let tmp = tempfile::tempdir().expect("tempdir");
    let hook = EgressSecretProxyHook::new(Arc::clone(&proxy), tmp.path().join("ca-stage"));
    let job_id = test_job(10);
    let binding = EgressSecretBinding::proxy_injected(
        "OPENAI_API_KEY",
        "sk-live-secret-v1",
        vec![AllowHostPattern::parse("api.openai.com").expect("valid host")],
        SecretInjectionScope::default(),
    );

    let p1 = hook
        .prepare_sandbox(
            job_id,
            1,
            1,
            PlacementEpoch(1),
            std::slice::from_ref(&binding),
        )
        .expect("prepare attempt 1");
    let ca1 = p1.ca_pem_host_path.expect("ca1 path");
    assert!(ca1.exists());

    // Newer placement (attempt=2, epoch=2) supersedes attempt 1.
    let p2 = hook
        .prepare_sandbox(job_id, 1, 2, PlacementEpoch(2), &[binding])
        .expect("prepare attempt 2");
    let ca2 = p2.ca_pem_host_path.expect("ca2 path");
    assert_ne!(ca1, ca2);
    assert!(!ca1.exists(), "superseded CA file should be cleaned up");
    assert!(ca2.exists(), "live CA file must exist");
    assert_eq!(hook.tracked_count(), 1);
    assert_eq!(proxy.stats().registered_sandboxes, 1);

    // Stale teardown for (attempt=1, epoch=1) must NOT touch live (attempt=2, epoch=2).
    hook.on_exit_committed(job_id, 1, PlacementEpoch(1));
    assert_eq!(hook.tracked_count(), 1);
    assert_eq!(proxy.stats().registered_sandboxes, 1);
    assert!(ca2.exists(), "stale teardown must not delete live CA file");

    // Stale teardown with mismatched epoch must also be ignored.
    hook.on_exit_committed(job_id, 2, PlacementEpoch(1));
    assert_eq!(hook.tracked_count(), 1);
    assert_eq!(proxy.stats().registered_sandboxes, 1);
    assert!(ca2.exists());

    // Matching teardown cleans up proxy registration and staged CA file.
    hook.on_exit_committed(job_id, 2, PlacementEpoch(2));
    assert_eq!(hook.tracked_count(), 0);
    assert_eq!(proxy.stats().registered_sandboxes, 0);
    assert!(
        !ca2.exists(),
        "matching teardown must delete staged CA file"
    );

    // Repeated teardown is idempotent.
    hook.on_exit_committed(job_id, 2, PlacementEpoch(2));
    assert_eq!(hook.tracked_count(), 0);
    assert_eq!(proxy.stats().registered_sandboxes, 0);
}

#[test]
fn rollback_on_ca_staging_failure_unregisters_proxy_cleanly() {
    let proxy = start_test_proxy();
    let tmp = tempfile::tempdir().expect("tempdir");
    // Create a regular file where the CA stage root directory is expected so staging fails.
    let blocking_file = tmp.path().join("not-a-dir");
    fs::write(&blocking_file, b"occupied").expect("create blocking file");

    let hook = EgressSecretProxyHook::new(Arc::clone(&proxy), &blocking_file);
    let binding = EgressSecretBinding::proxy_injected(
        "OPENAI_API_KEY",
        "sk-rollback-secret",
        vec![AllowHostPattern::parse("api.openai.com").expect("valid host")],
        SecretInjectionScope::default(),
    );

    let err = hook
        .prepare_sandbox(test_job(99), 5, 1, PlacementEpoch(1), &[binding])
        .expect_err("CA staging into regular file must fail");
    assert!(
        matches!(err, EgressSecretHookError::CaStage(_)),
        "expected CaStage error, got {err:?}"
    );
    assert_eq!(hook.tracked_count(), 0);
    assert_eq!(
        proxy.stats().registered_sandboxes,
        0,
        "proxy registration must be rolled back on CA staging failure"
    );
}

#[test]
fn guest_proxy_addr_ca_path_and_no_proxy_overrides_apply() {
    let proxy = start_test_proxy();
    let tmp = tempfile::tempdir().expect("tempdir");
    let custom_addr: SocketAddr = "10.200.0.1:3128".parse().expect("valid addr");
    let custom_ca = "/run/rvisor/egress-ca.pem";
    let custom_no_proxy = "localhost,10.0.0.0/8";

    let hook = EgressSecretProxyHook::new(Arc::clone(&proxy), tmp.path().join("ca"))
        .with_guest_proxy_addr(custom_addr)
        .with_guest_ca_path(custom_ca)
        .with_no_proxy(custom_no_proxy);

    assert_eq!(hook.proxy_addr(), custom_addr);

    let binding = EgressSecretBinding::proxy_injected(
        "STRIPE_KEY",
        "sk_live_override_test",
        vec![AllowHostPattern::parse("api.stripe.com").expect("valid host")],
        SecretInjectionScope::default(),
    );
    let prepared = hook
        .prepare_sandbox(test_job(55), 3, 1, PlacementEpoch(1), &[binding])
        .expect("prepare with overrides");

    let map = env_map(&prepared.guest_env);
    let http_proxy = *map.get("HTTP_PROXY").expect("HTTP_PROXY");
    assert!(
        http_proxy.ends_with(&format!("@{custom_addr}")),
        "expected custom guest proxy addr in {http_proxy}"
    );
    assert_eq!(map.get("SSL_CERT_FILE"), Some(&custom_ca));
    assert_eq!(map.get("REQUESTS_CA_BUNDLE"), Some(&custom_ca));
    assert_eq!(map.get("NODE_EXTRA_CA_CERTS"), Some(&custom_ca));
    assert_eq!(map.get("NO_PROXY"), Some(&custom_no_proxy));
    assert_eq!(map.get("no_proxy"), Some(&custom_no_proxy));
}

#[test]
fn concurrent_stale_teardown_never_unregisters_newer_placement() {
    let proxy = start_test_proxy();
    let tmp = tempfile::tempdir().expect("tempdir");
    let hook = Arc::new(EgressSecretProxyHook::new(
        Arc::clone(&proxy),
        tmp.path().join("ca"),
    ));
    let job_id = test_job(88);
    let binding = EgressSecretBinding::proxy_injected(
        "CONCURRENT_KEY",
        "sk-concurrent-secret",
        vec![AllowHostPattern::parse("api.example.com").expect("valid host")],
        SecretInjectionScope::default(),
    );

    for iter in 1u32..=12 {
        let old_attempt = iter * 2 - 1;
        let new_attempt = iter * 2;
        hook.prepare_sandbox(
            job_id,
            9,
            old_attempt,
            PlacementEpoch(u64::from(old_attempt)),
            std::slice::from_ref(&binding),
        )
        .expect("prepare old placement");

        let hook_a = Arc::clone(&hook);
        let hook_b = Arc::clone(&hook);
        let binding_b = binding.clone();

        let t_teardown = std::thread::spawn(move || {
            hook_a.on_exit_committed(job_id, old_attempt, PlacementEpoch(u64::from(old_attempt)));
        });
        let t_prepare = std::thread::spawn(move || {
            hook_b
                .prepare_sandbox(
                    job_id,
                    9,
                    new_attempt,
                    PlacementEpoch(u64::from(new_attempt)),
                    &[binding_b],
                )
                .expect("prepare new placement")
        });

        t_teardown.join().expect("teardown thread");
        let newer = t_prepare.join().expect("prepare thread");
        assert_eq!(hook.tracked_count(), 1);
        assert_eq!(
            proxy.stats().registered_sandboxes,
            1,
            "stale teardown must never unregister newer placement on iter {iter}"
        );
        assert!(
            newer
                .ca_pem_host_path
                .as_ref()
                .expect("newer CA path")
                .exists(),
            "newer CA PEM file must remain intact on iter {iter}"
        );
    }
}
