use std::net::Ipv6Addr;

use super::*;
use crate::egress_proxy::types::{EgressProxyConfig, PLACEHOLDER_PREFIX};

fn start_test_admin() -> (
    tempfile::TempDir,
    Arc<EgressProxyServer>,
    EgressProxyAdminServer,
    EgressProxyAdminClient,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let sock = dir.path().join("egress-admin.sock");
    let proxy = Arc::new(
        EgressProxyServer::start(EgressProxyConfig {
            worker_threads: 1,
            allow_private_upstreams: true,
            ..EgressProxyConfig::default()
        })
        .expect("start proxy"),
    );
    let admin =
        EgressProxyAdminServer::start(&sock, Arc::clone(&proxy), DEFAULT_EGRESS_PROXY_GATEWAY_IP)
            .expect("start admin server");
    let client = EgressProxyAdminClient::connect(&sock);
    (dir, proxy, admin, client)
}

#[test]
fn gateway_ip_helpers_preserve_port_and_redirect_ip() {
    let proxy_listen = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 31280);
    assert_eq!(
        egress_proxy_uplink_redirect(DEFAULT_EGRESS_PROXY_GATEWAY_IP, proxy_listen),
        (
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        )
    );
    assert_eq!(
        sandbox_proxy_gateway_addr(DEFAULT_EGRESS_PROXY_GATEWAY_IP, proxy_listen),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)), 31280)
    );

    let v6_gw = IpAddr::V6(Ipv6Addr::LOCALHOST);
    let v6_listen = SocketAddr::new(v6_gw, 4444);
    assert_eq!(sandbox_proxy_gateway_addr(v6_gw, v6_listen), v6_listen);
}

#[test]
fn admin_socket_mode_is_0600_and_refuses_non_socket_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let regular_file = dir.path().join("not-a-socket");
    std::fs::write(&regular_file, b"keep me").expect("write regular file");

    let proxy = Arc::new(
        EgressProxyServer::start(EgressProxyConfig {
            worker_threads: 1,
            ..EgressProxyConfig::default()
        })
        .expect("start proxy"),
    );

    let err = EgressProxyAdminServer::start(
        &regular_file,
        Arc::clone(&proxy),
        DEFAULT_EGRESS_PROXY_GATEWAY_IP,
    )
    .err()
    .expect("must fail closed on regular file");
    assert!(matches!(err, EgressProxyAdminError::Io(_)));
    assert_eq!(std::fs::read(&regular_file).unwrap(), b"keep me");

    let sock = dir.path().join("admin.sock");
    let mut admin =
        EgressProxyAdminServer::start(&sock, proxy, DEFAULT_EGRESS_PROXY_GATEWAY_IP).unwrap();
    let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    admin.shutdown();
    assert!(!sock.exists(), "socket file must be removed on shutdown");
}

#[test]
fn debug_redacts_secret_values_and_proxy_tokens() {
    let rule = AdminRuleSpec {
        name: "openai".to_owned(),
        env_name: Some("OPENAI_API_KEY".to_owned()),
        placeholder: None,
        value: "sk-super-secret-value-9999".to_owned(),
        allow_hosts: vec!["api.openai.com".to_owned()],
        scope: None,
    };
    let rule_dbg = format!("{rule:?}");
    assert!(
        !rule_dbg.contains("sk-super-secret-value-9999"),
        "{rule_dbg}"
    );
    assert!(rule_dbg.contains("[REDACTED]"), "{rule_dbg}");

    let (_dir, _proxy, _admin, client) = start_test_admin();
    let reg = client
        .register_sandbox(JobId::new(1, 10), 42, None, &[rule])
        .expect("register sandbox");
    let reg_dbg = format!("{reg:?}");
    assert!(!reg_dbg.contains(&reg.proxy_token), "{reg_dbg}");
    assert!(!reg_dbg.contains(&reg.proxy_url), "{reg_dbg}");
    assert!(reg_dbg.contains("[REDACTED]"), "{reg_dbg}");
}

#[test]
fn admin_rpc_health_register_duplicate_update_stats_and_delete() {
    let (_dir, proxy, _admin, client) = start_test_admin();
    let expected_gw =
        sandbox_proxy_gateway_addr(DEFAULT_EGRESS_PROXY_GATEWAY_IP, proxy.local_addr());

    let health = client.health().expect("health");
    assert!(health.ok);
    assert_eq!(health.listen_addr, proxy.local_addr());
    assert_eq!(health.gateway_addr, expected_gw);

    let job_id = JobId::new(1, 77);
    let secret = "sk-live-do-not-leak-abc123";
    let reg = client
        .register_sandbox(
            job_id,
            99,
            None,
            &[AdminRuleSpec {
                name: "openai".to_owned(),
                env_name: Some("OPENAI_API_KEY".to_owned()),
                placeholder: None,
                value: secret.to_owned(),
                allow_hosts: vec!["api.openai.com".to_owned(), "*.openai.com".to_owned()],
                scope: None,
            }],
        )
        .expect("register sandbox");

    assert_eq!(reg.job_id, job_id);
    assert_eq!(reg.tenant_id, 99);
    assert_eq!(reg.gateway_addr, expected_gw);
    assert!(reg.ca_cert_pem.contains("BEGIN CERTIFICATE"));
    assert_eq!(
        reg.proxy_url,
        format!("http://rvproxy:{}@{expected_gw}", reg.proxy_token)
    );
    let openai_env = reg
        .guest_env
        .iter()
        .find(|(k, _)| k == "OPENAI_API_KEY")
        .map(|(_, v)| v.as_str())
        .expect("OPENAI_API_KEY in guest_env");
    assert!(openai_env.starts_with(PLACEHOLDER_PREFIX));
    assert_ne!(openai_env, secret);

    // Duplicate registration returns 409 Conflict.
    let dup = client
        .register_sandbox(job_id, 99, None, &[])
        .expect_err("duplicate must conflict");
    assert!(
        matches!(dup, EgressProxyAdminError::HttpStatus { status: 409, .. }),
        "expected 409, got {dup:?}"
    );

    // Stats reflect 1 registered sandbox.
    let stats = client.stats().expect("stats");
    assert_eq!(stats.registered_sandboxes, 1);

    // Update rules succeeds and preserves count.
    let count = client
        .update_sandbox_rules(
            job_id,
            &[AdminRuleSpec {
                name: "openai".to_owned(),
                env_name: Some("OPENAI_API_KEY".to_owned()),
                placeholder: Some(openai_env.to_owned()),
                value: "sk-rotated-value-456".to_owned(),
                allow_hosts: vec!["api.openai.com".to_owned()],
                scope: Some(SecretInjectionScope {
                    headers: true,
                    body: true,
                    max_body_bytes: 65_536,
                }),
            }],
        )
        .expect("update rules");
    assert_eq!(count, 1);

    // Validation failure returns 400 and never echoes secret value.
    let bad_err = client
        .update_sandbox_rules(
            job_id,
            &[AdminRuleSpec {
                name: "bad".to_owned(),
                env_name: None,
                placeholder: Some("bad_prefix".to_owned()),
                value: secret.to_owned(),
                allow_hosts: vec!["api.openai.com".to_owned()],
                scope: None,
            }],
        )
        .expect_err("invalid placeholder must fail");
    match bad_err {
        EgressProxyAdminError::HttpStatus {
            status: 400,
            message,
        } => {
            assert!(!message.contains(secret), "error leaked secret: {message}");
        }
        other => panic!("expected 400 Bad Request, got {other:?}"),
    }

    // Delete succeeds, second delete returns 404.
    client.unregister_sandbox(job_id).expect("unregister");
    assert_eq!(client.stats().unwrap().registered_sandboxes, 0);
    let missing = client
        .unregister_sandbox(job_id)
        .expect_err("second delete must 404");
    assert!(matches!(
        missing,
        EgressProxyAdminError::HttpStatus { status: 404, .. }
    ));

    // Update on unregistered sandbox returns 404.
    let missing_put = client
        .update_sandbox_rules(job_id, &[])
        .expect_err("update missing must 404");
    assert!(matches!(
        missing_put,
        EgressProxyAdminError::HttpStatus { status: 404, .. }
    ));
}

#[test]
fn raw_protocol_rejects_malformed_json_without_echoing_secret() {
    let (_dir, _proxy, admin, _client) = start_test_admin();
    let mut stream = UnixStream::connect(admin.socket_path()).expect("connect raw unix");
    let secret = "sk-never-echo-this-raw-secret";
    let body = format!("{{\"job_id\":\"broken\",\"value\":\"{secret}\"");
    let req = format!(
        "POST /sandboxes HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(req.as_bytes()).unwrap();
    stream.flush().unwrap();

    let mut resp = String::new();
    stream.read_to_string(&mut resp).unwrap();
    assert!(resp.starts_with("HTTP/1.1 400 Bad Request"), "{resp}");
    assert!(!resp.contains(secret), "response leaked secret: {resp}");
}

#[test]
fn redirect_maps_unspecified_bind_ips_to_loopback() {
    let gw = DEFAULT_EGRESS_PROXY_GATEWAY_IP;
    assert_eq!(
        egress_proxy_uplink_redirect(gw, "0.0.0.0:31280".parse().unwrap()),
        (gw, IpAddr::V4(Ipv4Addr::LOCALHOST))
    );
    assert_eq!(
        egress_proxy_uplink_redirect(gw, "[::]:31280".parse().unwrap()),
        (gw, IpAddr::V6(std::net::Ipv6Addr::LOCALHOST))
    );
}

#[test]
fn register_sandbox_upserts_while_register_sandbox_exclusive_rejects_duplicates() {
    let (_dir, proxy, _admin, _client) = start_test_admin();
    let job_id = JobId::new(1, 77);

    let first = proxy.register_sandbox(job_id, 42, vec![]).expect("first");
    assert_eq!(proxy.stats().registered_sandboxes, 1);

    // Exclusive registration rejects the duplicate job_id.
    let dup = proxy
        .register_sandbox_exclusive(job_id, 42, vec![])
        .expect_err("exclusive duplicate must fail");
    assert!(matches!(dup, EgressProxyError::SandboxAlreadyRegistered(id) if id == job_id));

    // In-process upsert replaces token and CA cleanly (required by rvisor-worker placement fencing).
    let second = proxy
        .register_sandbox(job_id, 42, vec![])
        .expect("upsert replacement must succeed");
    assert_eq!(proxy.stats().registered_sandboxes, 1);
    assert_ne!(first.proxy_token(), second.proxy_token());
    assert_ne!(first.ca_cert_pem(), second.ca_cert_pem());
}
