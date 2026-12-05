#![forbid(unsafe_code)]

//! End-to-end integration tests for the worker-local Unix-socket egress proxy
//! admin RPC (`EgressProxyAdminServer` / `EgressProxyAdminClient`) and
//! `rvisor-worker-switch` CLI egress proxy wiring.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::io::{BufRead, BufReader};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use bytes::Bytes;
use http::header;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1 as h1_client;
use hyper::server::conn::http1 as h1_server;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rvisor_common::base64;
use rvisor_protocol::JobId;
use rvisor_worker_switch::{
    AdminRuleSpec, DEFAULT_EGRESS_PROXY_GATEWAY_IP, EgressProxyAdminClient, EgressProxyAdminServer,
    EgressProxyConfig, EgressProxyServer, EphemeralCa, PLACEHOLDER_PREFIX, PROXY_AUTH_USERNAME,
    sandbox_proxy_gateway_addr,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

fn block_on<F: Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build test tokio runtime")
        .block_on(fut)
}

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn decode_pem_cert_der(pem: &str) -> Vec<u8> {
    let b64: String = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("-----"))
        .collect();
    base64::decode_std(&b64).expect("valid PEM base64")
}

fn basic_auth_header(token: &str) -> String {
    let creds = format!("{PROXY_AUTH_USERNAME}:{token}");
    format!("Basic {}", base64::encode_std(creds.as_bytes()))
}

fn build_client_tls_config(trusted_roots_der: &[&[u8]]) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    for der in trusted_roots_der {
        roots
            .add(CertificateDer::from(der.to_vec()))
            .expect("add trusted root cert");
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("safe default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(cfg)
}

async fn echo_handler(req: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
    let auth = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let body_bytes = req
        .into_body()
        .collect()
        .await
        .map(|c| c.to_bytes())
        .unwrap_or_default();
    let body_str = String::from_utf8_lossy(&body_bytes);
    let payload = format!("AUTH={auth}\nBODY={body_str}");
    Ok(Response::builder()
        .status(StatusCode::OK)
        .body(Full::new(Bytes::from(payload)))
        .expect("valid echo response"))
}

async fn spawn_tls_echo_server(ca: &EphemeralCa, host: &str) -> SocketAddr {
    let leaf = ca.issue_leaf(host).expect("issue upstream leaf cert");
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let chain = vec![
        CertificateDer::from(leaf.cert_der().to_vec()),
        CertificateDer::from(ca.ca_cert_der().to_vec()),
    ];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        leaf.private_key_pkcs8_der().to_vec(),
    ));
    let mut server_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("safe default TLS versions")
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .expect("valid upstream ServerConfig");
    server_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(server_cfg));

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind tls echo");
    let addr = listener.local_addr().expect("tls echo local_addr");

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(stream).await else {
                    return;
                };
                let _ = h1_server::Builder::new()
                    .serve_connection(TokioIo::new(tls), service_fn(echo_handler))
                    .await;
            });
        }
    });

    addr
}

async fn send_connect(
    proxy_addr: SocketAddr,
    target_host: &str,
    target_port: u16,
    proxy_auth: &str,
) -> (u16, String, TcpStream) {
    let mut stream = TcpStream::connect(proxy_addr)
        .await
        .expect("connect to proxy");
    let req = format!(
        "CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\nProxy-Authorization: {proxy_auth}\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .await
        .expect("write CONNECT");

    let mut resp_bytes = Vec::new();
    let mut byte = [0u8; 1];
    while !resp_bytes.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).await.expect("read CONNECT response");
        assert!(n > 0, "proxy closed before completing CONNECT response");
        resp_bytes.push(byte[0]);
        assert!(resp_bytes.len() < 8192, "CONNECT response header too large");
    }

    let head = String::from_utf8_lossy(&resp_bytes).into_owned();
    let first_line = head.lines().next().expect("status line");
    let code: u16 = first_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status code");
    (code, head, stream)
}

async fn https_get_via_proxy(
    proxy_addr: SocketAddr,
    target_host: &str,
    proxy_auth: &str,
    client_tls_cfg: Arc<rustls::ClientConfig>,
    auth_header: &str,
) -> (StatusCode, String) {
    let (code, head, stream) = send_connect(proxy_addr, target_host, 443, proxy_auth).await;
    assert_eq!(code, 200, "expected 200 CONNECT, got {code}: {head}");

    let connector = TlsConnector::from(client_tls_cfg);
    let server_name = ServerName::try_from(target_host.to_owned()).expect("valid ServerName");
    let tls_stream = connector
        .connect(server_name, stream)
        .await
        .expect("TLS handshake over CONNECT tunnel");

    let (mut sender, conn) = h1_client::handshake(TokioIo::new(tls_stream))
        .await
        .expect("h1 handshake over TLS");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let req = Request::builder()
        .method(Method::GET)
        .uri("/v1/models")
        .header(header::HOST, target_host)
        .header(header::AUTHORIZATION, auth_header)
        .body(Full::new(Bytes::new()))
        .expect("build inner HTTPS request");
    let resp = sender.send_request(req).await.expect("send HTTPS request");
    let status = resp.status();
    let body = resp
        .into_body()
        .collect()
        .await
        .expect("read response body")
        .to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[test]
fn admin_rpc_full_lifecycle_register_mitm_rotate_stats_and_unregister() {
    block_on(async {
        let upstream_ca = EphemeralCa::generate().expect("generate upstream CA");
        let upstream_addr = spawn_tls_echo_server(&upstream_ca, "api.openai.com").await;

        let mut host_overrides = HashMap::new();
        host_overrides.insert("api.openai.com".to_owned(), upstream_addr);

        let proxy = Arc::new(
            EgressProxyServer::start(EgressProxyConfig {
                worker_threads: 2,
                allow_private_upstreams: true,
                extra_upstream_roots_der: vec![upstream_ca.ca_cert_der().to_vec()],
                host_overrides,
                ..EgressProxyConfig::default()
            })
            .expect("start egress proxy"),
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("egress-admin.sock");
        let mut admin = EgressProxyAdminServer::start(
            &sock_path,
            Arc::clone(&proxy),
            DEFAULT_EGRESS_PROXY_GATEWAY_IP,
        )
        .expect("start admin server");

        let mode = std::fs::metadata(&sock_path)
            .expect("stat admin socket")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "admin socket must have 0600 permissions");

        let client = EgressProxyAdminClient::connect(&sock_path);
        let expected_gw =
            sandbox_proxy_gateway_addr(DEFAULT_EGRESS_PROXY_GATEWAY_IP, proxy.local_addr());

        let health = client.health().expect("admin health");
        assert!(health.ok);
        assert_eq!(health.listen_addr, proxy.local_addr());
        assert_eq!(health.gateway_addr, expected_gw);

        let job_id = JobId::new(1, 501);
        let initial_secret = "sk-initial-secret-1111";
        let reg = client
            .register_sandbox(
                job_id,
                42,
                None,
                &[AdminRuleSpec {
                    name: "openai".to_owned(),
                    env_name: Some("OPENAI_API_KEY".to_owned()),
                    placeholder: None,
                    value: initial_secret.to_owned(),
                    allow_hosts: vec!["api.openai.com".to_owned()],
                    scope: None,
                }],
            )
            .expect("register sandbox via admin RPC");

        assert_eq!(reg.gateway_addr, expected_gw);
        assert_eq!(
            reg.proxy_url,
            format!(
                "http://{PROXY_AUTH_USERNAME}:{}@{expected_gw}",
                reg.proxy_token
            )
        );
        let placeholder = reg
            .guest_env
            .iter()
            .find(|(k, _)| k == "OPENAI_API_KEY")
            .map(|(_, v)| v.clone())
            .expect("OPENAI_API_KEY in guest_env");
        assert!(placeholder.starts_with(PLACEHOLDER_PREFIX));
        assert_ne!(placeholder, initial_secret);

        let sandbox_ca_der = decode_pem_cert_der(&reg.ca_cert_pem);
        let client_tls_cfg = build_client_tls_config(&[&sandbox_ca_der]);
        let proxy_auth = basic_auth_header(&reg.proxy_token);

        // 1. Initial MITM HTTPS request injects initial_secret.
        let (status, body) = https_get_via_proxy(
            proxy.local_addr(),
            "api.openai.com",
            &proxy_auth,
            Arc::clone(&client_tls_cfg),
            &format!("Bearer {placeholder}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(&format!("AUTH=Bearer {initial_secret}")),
            "{body}"
        );
        assert!(!body.contains(&placeholder), "{body}");

        // 2. Rotate secret via PUT /sandboxes/<job_id>/rules keeping same placeholder.
        let rotated_secret = "sk-rotated-secret-2222";
        let updated_count = client
            .update_sandbox_rules(
                job_id,
                &[AdminRuleSpec {
                    name: "openai".to_owned(),
                    env_name: Some("OPENAI_API_KEY".to_owned()),
                    placeholder: Some(placeholder.clone()),
                    value: rotated_secret.to_owned(),
                    allow_hosts: vec!["api.openai.com".to_owned()],
                    scope: None,
                }],
            )
            .expect("rotate secret via admin RPC");
        assert_eq!(updated_count, 1);

        let (status2, body2) = https_get_via_proxy(
            proxy.local_addr(),
            "api.openai.com",
            &proxy_auth,
            Arc::clone(&client_tls_cfg),
            &format!("Bearer {placeholder}"),
        )
        .await;
        assert_eq!(status2, StatusCode::OK);
        assert!(
            body2.contains(&format!("AUTH=Bearer {rotated_secret}")),
            "{body2}"
        );
        assert!(!body2.contains(initial_secret), "{body2}");

        // 3. Verify stats via admin RPC.
        let stats = client.stats().expect("admin stats");
        assert_eq!(stats.registered_sandboxes, 1);
        assert!(stats.connect_mitm >= 2, "{stats:?}");
        assert!(stats.header_substitutions >= 2, "{stats:?}");

        // 4. Unregister sandbox and verify subsequent CONNECT is rejected with 407.
        client
            .unregister_sandbox(job_id)
            .expect("unregister sandbox via admin RPC");
        let (code, head, _stream) =
            send_connect(proxy.local_addr(), "api.openai.com", 443, &proxy_auth).await;
        assert_eq!(
            code, 407,
            "expected 407 after unregister, got {code}: {head}"
        );

        admin.shutdown();
        assert!(!sock_path.exists());
    });
}

#[test]
fn cli_spawns_switch_with_egress_proxy_and_admin_socket_live() {
    let dir = tempfile::tempdir().expect("tempdir");
    let key_path = dir.path().join("tunnel.key");
    std::fs::write(&key_path, "ab".repeat(32)).expect("write tunnel key");
    let sock_path = dir.path().join("admin.sock");

    let bin = env!("CARGO_BIN_EXE_rvisor-worker-switch");
    let mut child = Command::new(bin)
        .arg("--tunnel-key-file")
        .arg(&key_path)
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--egress-proxy-listen")
        .arg("127.0.0.1:0")
        .arg("--egress-proxy-admin-socket")
        .arg(&sock_path)
        .arg("--egress-proxy-gateway-ip")
        .arg("100.64.0.1")
        .arg("--egress-proxy-allow-private-upstreams")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor-worker-switch");

    let stdout = child.stdout.take().expect("take stdout");
    let guard = ChildGuard::new(child);

    let mut reader = BufReader::new(stdout);
    let mut ready_line = String::new();
    reader
        .read_line(&mut ready_line)
        .expect("read ready line from switch");
    assert!(
        ready_line.starts_with("rvisor-worker-switch ready "),
        "unexpected stdout: {ready_line:?}"
    );

    let mut proxy_addr: Option<SocketAddr> = None;
    let mut admin_path: Option<String> = None;
    for token in ready_line.split_whitespace() {
        if let Some(v) = token.strip_prefix("egress_proxy=") {
            proxy_addr = Some(v.parse().expect("valid egress_proxy addr"));
        } else if let Some(v) = token.strip_prefix("egress_proxy_admin=") {
            admin_path = Some(v.to_owned());
        }
    }
    let proxy_addr = proxy_addr.expect("egress_proxy=<addr> in ready line");
    let admin_path = admin_path.expect("egress_proxy_admin=<path> in ready line");
    assert_eq!(admin_path, sock_path.display().to_string());

    let mode = std::fs::metadata(&sock_path)
        .expect("stat live admin socket")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    let client = EgressProxyAdminClient::connect(&sock_path);
    let health = client.health().expect("live admin health");
    assert!(health.ok);
    assert_eq!(health.listen_addr, proxy_addr);
    assert_eq!(
        health.gateway_addr,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)), proxy_addr.port())
    );

    let job_id = JobId::new(1, 909);
    let reg = client
        .register_sandbox(
            job_id,
            7,
            None,
            &[AdminRuleSpec {
                name: "demo".to_owned(),
                env_name: Some("DEMO_TOKEN".to_owned()),
                placeholder: None,
                value: "secret-live-cli-test".to_owned(),
                allow_hosts: vec!["api.example.com".to_owned()],
                scope: None,
            }],
        )
        .expect("live admin register_sandbox");
    assert_eq!(reg.job_id, job_id);
    assert_eq!(reg.gateway_addr, health.gateway_addr);

    let stats = client.stats().expect("live admin stats");
    assert_eq!(stats.registered_sandboxes, 1);

    client
        .unregister_sandbox(job_id)
        .expect("live admin unregister_sandbox");
    assert_eq!(
        client
            .stats()
            .expect("stats after delete")
            .registered_sandboxes,
        0
    );

    drop(guard);

    // Verify --self-check binds, prints ready line, exits 0, and cleans up admin socket.
    let selfcheck_sock = dir.path().join("selfcheck.sock");
    let output = Command::new(bin)
        .arg("--self-check")
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--egress-proxy-listen")
        .arg("127.0.0.1:0")
        .arg("--egress-proxy-admin-socket")
        .arg(&selfcheck_sock)
        .arg("--egress-proxy-gateway-ip")
        .arg("100.64.0.1")
        .output()
        .expect("run --self-check");
    assert!(
        output.status.success(),
        "--self-check failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let selfcheck_out = String::from_utf8_lossy(&output.stdout);
    assert!(
        selfcheck_out.contains("rvisor-worker-switch ready ")
            && selfcheck_out.contains("egress_proxy=")
            && selfcheck_out.contains("egress_proxy_admin="),
        "unexpected --self-check stdout: {selfcheck_out:?}"
    );
    assert!(
        !selfcheck_sock.exists(),
        "--self-check must clean up admin socket file"
    );
}
