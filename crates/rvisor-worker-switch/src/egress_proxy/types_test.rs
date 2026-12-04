use std::net::SocketAddr;

use rvisor_protocol::JobId;

use super::*;

#[test]
fn allow_host_pattern_exact_and_wildcard_matching() {
    let exact = AllowHostPattern::parse("API.OpenAI.COM").unwrap();
    assert_eq!(exact.as_str(), "api.openai.com");
    assert!(!exact.is_wildcard());
    assert!(exact.matches("api.openai.com"));
    assert!(exact.matches("API.OPENAI.COM"));
    assert!(exact.matches("api.openai.com."));
    assert!(!exact.matches("sub.api.openai.com"));
    assert!(!exact.matches("openai.com"));
    assert!(!exact.matches("evil-api.openai.com"));

    let wild = AllowHostPattern::parse("*.OpenAI.com").unwrap();
    assert_eq!(wild.as_str(), "*.openai.com");
    assert!(wild.is_wildcard());
    assert!(wild.matches("api.openai.com"));
    assert!(wild.matches("CHAT.openai.com"));
    assert!(!wild.matches("openai.com"));
    assert!(!wild.matches("a.b.openai.com"));
    assert!(!wild.matches("evil-openai.com"));
    assert!(!wild.matches(".openai.com"));
    assert!(!wild.matches(""));
}

#[test]
fn allow_host_pattern_rejects_malformed() {
    for bad in [
        "",
        "*",
        "*.",
        "*.com",
        "*.*.example.com",
        "api.*.example.com",
        "api.openai.com:443",
        "api.openai.com/v1",
        " api.openai.com",
        "api.openai.com\r\n",
        ".openai.com",
        "openai.com.",
        "a..openai.com",
        "-bad.openai.com",
        "bad-.openai.com",
        "bad_label.openai.com",
    ] {
        assert!(
            AllowHostPattern::parse(bad).is_err(),
            "expected pattern {bad:?} to be rejected"
        );
    }
}

#[test]
fn generate_placeholder_format_and_uniqueness() {
    let a = generate_placeholder().unwrap();
    let b = generate_placeholder().unwrap();
    assert!(a.starts_with(PLACEHOLDER_PREFIX));
    assert_eq!(a.len(), PLACEHOLDER_PREFIX.len() + 32);
    assert_ne!(a, b);
    assert!(
        a[PLACEHOLDER_PREFIX.len()..]
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
}

#[test]
fn secret_rule_validation_and_debug_redaction() {
    let ph = generate_placeholder().unwrap();
    let real_secret = "sk-live-super-secret-value-9999";
    let rule = EgressSecretRule {
        name: "openai".into(),
        env_name: Some("OPENAI_API_KEY".into()),
        placeholder: ph.clone(),
        value: real_secret.into(),
        allow_hosts: vec![AllowHostPattern::parse("api.openai.com").unwrap()],
        scope: SecretInjectionScope::default(),
    };
    rule.validate().unwrap();
    assert!(rule.scope.headers);
    assert!(!rule.scope.body);
    assert_eq!(rule.scope.max_body_bytes, DEFAULT_MAX_BODY_BYTES);

    let dbg = format!("{rule:?}");
    assert!(
        !dbg.contains(real_secret),
        "Debug leaked secret value: {dbg}"
    );
    assert!(dbg.contains("[REDACTED]"));

    // Empty allow_hosts must fail closed.
    let mut bad_hosts = rule.clone();
    bad_hosts.allow_hosts.clear();
    assert!(bad_hosts.validate().is_err());

    // Wrong placeholder prefix must fail.
    let mut bad_prefix = rule.clone();
    bad_prefix.placeholder = "wrong_prefix_12345678".into();
    assert!(bad_prefix.validate().is_err());

    // Short placeholder suffix must fail.
    let mut bad_short = rule.clone();
    bad_short.placeholder = format!("{PLACEHOLDER_PREFIX}1234567");
    assert!(bad_short.validate().is_err());

    // Whitespace in placeholder must fail.
    let mut bad_ws = rule.clone();
    bad_ws.placeholder = format!("{PLACEHOLDER_PREFIX}1234 5678");
    assert!(bad_ws.validate().is_err());

    // Invalid env_name must fail.
    let mut bad_env = rule.clone();
    bad_env.env_name = Some("123_INVALID".into());
    assert!(bad_env.validate().is_err());
}

#[test]
fn sandbox_proxy_handle_guest_env_and_redacted_debug() {
    let token = "deadbeef0123456789abcdef0123456789abcdef0123456789abcdef01234567";
    let ph = "rvsec_ph_0123456789abcdef0123456789abcdef";
    let handle = SandboxProxyHandle::new(
        JobId {
            shard: 1,
            sequence: 42,
        },
        7,
        "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n".into(),
        vec![0x30, 0x82],
        token.into(),
        vec![("OPENAI_API_KEY".into(), ph.into())],
    );

    let dbg = format!("{handle:?}");
    assert!(!dbg.contains(token), "Debug leaked proxy_token: {dbg}");
    assert!(dbg.contains("[REDACTED]"));

    let addr: SocketAddr = "127.0.0.1:3128".parse().unwrap();
    let expected_url = format!("http://{PROXY_AUTH_USERNAME}:{token}@127.0.0.1:3128");
    assert_eq!(handle.proxy_url(addr), expected_url);

    let env = handle.guest_env(addr, "/etc/rvisor/egress-ca.pem");
    assert!(env.contains(&("HTTP_PROXY".into(), expected_url.clone())));
    assert!(env.contains(&("http_proxy".into(), expected_url.clone())));
    assert!(env.contains(&("HTTPS_PROXY".into(), expected_url.clone())));
    assert!(env.contains(&("https_proxy".into(), expected_url)));
    assert!(env.contains(&("SSL_CERT_FILE".into(), "/etc/rvisor/egress-ca.pem".into())));
    assert!(env.contains(&(
        "REQUESTS_CA_BUNDLE".into(),
        "/etc/rvisor/egress-ca.pem".into()
    )));
    assert!(env.contains(&(
        "NODE_EXTRA_CA_CERTS".into(),
        "/etc/rvisor/egress-ca.pem".into()
    )));
    assert!(env.contains(&("OPENAI_API_KEY".into(), ph.into())));
}
