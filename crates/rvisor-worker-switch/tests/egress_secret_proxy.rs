#![forbid(unsafe_code)]

//! End-to-end integration tests for the per-worker zero-trust MITM egress
//! secret-injection proxy (`rvisor_worker_switch::egress_proxy`).

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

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
    AllowHostPattern, EgressProxyConfig, EgressProxyServer, EgressSecretRule, EphemeralCa,
    PROXY_AUTH_USERNAME, SecretInjectionScope, generate_placeholder,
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

fn job(seq: u64) -> JobId {
    JobId {
        shard: 1,
        sequence: seq,
    }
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
    let proxy_auth = req
        .headers()
        .get(header::PROXY_AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let content_len = req
        .headers()
        .get(header::CONTENT_LENGTH)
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

    let payload =
        format!("AUTH={auth}\nPROXY_AUTH={proxy_auth}\nCONTENT_LEN={content_len}\nBODY={body_str}");
    Ok(Response::builder()
        .status(StatusCode::OK)
        .body(Full::new(Bytes::from(payload)))
        .expect("valid echo response"))
}

/// Spawn a local HTTPS echo server with a leaf certificate for `host` signed by `ca`.
/// Returns `(listen_addr, leaf_cert_der)`.
async fn spawn_tls_echo_server(ca: &EphemeralCa, host: &str) -> (SocketAddr, Vec<u8>) {
    let leaf = ca.issue_leaf(host).expect("issue upstream leaf cert");
    let leaf_der = leaf.cert_der().to_vec();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let chain = vec![
        CertificateDer::from(leaf_der.clone()),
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

    (addr, leaf_der)
}

/// Spawn a local plaintext HTTP echo server on `127.0.0.1:0`.
async fn spawn_plain_echo_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind plain echo");
    let addr = listener.local_addr().expect("plain echo local_addr");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = h1_server::Builder::new()
                    .serve_connection(TokioIo::new(stream), service_fn(echo_handler))
                    .await;
            });
        }
    });
    addr
}

/// Send an HTTP `CONNECT` request to `proxy_addr` and read the response head byte-by-byte
/// so no post-CONNECT TLS bytes are over-read.
async fn send_connect(
    proxy_addr: SocketAddr,
    target_host: &str,
    target_port: u16,
    proxy_auth: Option<&str>,
) -> (u16, String, TcpStream) {
    let mut stream = TcpStream::connect(proxy_addr)
        .await
        .expect("connect to proxy");
    let mut req = format!(
        "CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\n"
    );
    if let Some(auth) = proxy_auth {
        req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    req.push_str("\r\n");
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

struct HttpsResult {
    status: StatusCode,
    body: String,
    peer_leaf_der: Vec<u8>,
}

async fn https_via_proxy(
    proxy_addr: SocketAddr,
    target_host: &str,
    proxy_auth: &str,
    client_tls_cfg: Arc<rustls::ClientConfig>,
    auth_header: Option<&str>,
    body: &str,
) -> HttpsResult {
    let (code, head, stream) = send_connect(proxy_addr, target_host, 443, Some(proxy_auth)).await;
    assert_eq!(code, 200, "expected 200 CONNECT, got {code}: {head}");

    let connector = TlsConnector::from(client_tls_cfg);
    let server_name = ServerName::try_from(target_host.to_owned()).expect("valid ServerName");
    let tls_stream = connector
        .connect(server_name, stream)
        .await
        .expect("TLS handshake over CONNECT tunnel");

    let peer_leaf_der = tls_stream
        .get_ref()
        .1
        .peer_certificates()
        .expect("peer certificates")
        .first()
        .expect("leaf cert")
        .as_ref()
        .to_vec();

    let (mut sender, conn) = h1_client::handshake(TokioIo::new(tls_stream))
        .await
        .expect("h1 handshake over TLS");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut req_builder = Request::builder()
        .method(Method::POST)
        .uri("/v1/echo")
        .header(header::HOST, target_host);
    if let Some(auth) = auth_header {
        req_builder = req_builder.header(header::AUTHORIZATION, auth);
    }
    let req = req_builder
        .body(Full::new(Bytes::from(body.to_owned())))
        .expect("build inner request");

    let resp = sender
        .send_request(req)
        .await
        .expect("send inner HTTPS request");
    let status = resp.status();
    let resp_bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect response body")
        .to_bytes();

    HttpsResult {
        status,
        body: String::from_utf8_lossy(&resp_bytes).into_owned(),
        peer_leaf_der,
    }
}

async fn plain_http_via_proxy(
    proxy_addr: SocketAddr,
    target_host: &str,
    proxy_auth: Option<&str>,
    auth_header: Option<&str>,
    body: &str,
) -> (StatusCode, String) {
    let stream = TcpStream::connect(proxy_addr)
        .await
        .expect("connect to proxy");
    let (mut sender, conn) = h1_client::handshake(TokioIo::new(stream))
        .await
        .expect("h1 handshake to proxy");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut req_builder = Request::builder()
        .method(Method::POST)
        .uri(format!("http://{target_host}/v1/echo"))
        .header(header::HOST, target_host);
    if let Some(pa) = proxy_auth {
        req_builder = req_builder.header(header::PROXY_AUTHORIZATION, pa);
    }
    if let Some(auth) = auth_header {
        req_builder = req_builder.header(header::AUTHORIZATION, auth);
    }
    let req = req_builder
        .body(Full::new(Bytes::from(body.to_owned())))
        .expect("build plain proxy request");

    let resp = sender.send_request(req).await.expect("send plain request");
    let status = resp.status();
    let resp_bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect plain response")
        .to_bytes();
    (status, String::from_utf8_lossy(&resp_bytes).into_owned())
}

#[test]
fn https_mitm_header_only_and_body_substitution_and_blind_passthrough() {
    block_on(async {
        let upstream_ca = EphemeralCa::generate().expect("upstream ca");
        let (allowed_addr, allowed_leaf_der) =
            spawn_tls_echo_server(&upstream_ca, "api.allowed.test").await;
        let (other_addr, other_leaf_der) = spawn_tls_echo_server(&upstream_ca, "other.test").await;

        let mut host_overrides = HashMap::new();
        host_overrides.insert("api.allowed.test".to_owned(), allowed_addr);
        host_overrides.insert("other.test".to_owned(), other_addr);

        let config = EgressProxyConfig {
            allow_private_upstreams: true,
            extra_upstream_roots_der: vec![upstream_ca.ca_cert_der().to_vec()],
            host_overrides,
            ..EgressProxyConfig::default()
        };
        let proxy = EgressProxyServer::start(config).expect("start proxy");

        // 1. Header-only rule (body=false by default).
        let ph_hdr = generate_placeholder().unwrap();
        let secret_hdr = "sk-real-header-secret-12345";
        let handle = proxy
            .register_sandbox(
                job(1),
                10,
                vec![EgressSecretRule {
                    name: "hdr-only".into(),
                    env_name: Some("OPENAI_API_KEY".into()),
                    placeholder: ph_hdr.clone(),
                    value: secret_hdr.into(),
                    allow_hosts: vec![AllowHostPattern::parse("api.allowed.test").unwrap()],
                    scope: SecretInjectionScope::default(),
                }],
            )
            .expect("register sandbox");

        let client_tls_sandbox_and_upstream =
            build_client_tls_config(&[handle.ca_cert_der(), upstream_ca.ca_cert_der()]);
        let proxy_auth = basic_auth_header(handle.proxy_token());

        // 1a. Allowlisted host: MITM'd, header replaced, body untouched, Proxy-Authorization stripped.
        let res = https_via_proxy(
            proxy.local_addr(),
            "api.allowed.test",
            &proxy_auth,
            Arc::clone(&client_tls_sandbox_and_upstream),
            Some(&format!("Bearer {ph_hdr}")),
            &format!("payload={ph_hdr}"),
        )
        .await;
        assert_eq!(res.status, StatusCode::OK);
        assert_ne!(
            res.peer_leaf_der, allowed_leaf_der,
            "allowlisted host must be MITM'd with sandbox-minted leaf cert"
        );
        assert!(res.body.contains(&format!("AUTH=Bearer {secret_hdr}\n")));
        assert!(res.body.contains("PROXY_AUTH=\n"));
        assert!(
            res.body.contains(&format!("BODY=payload={ph_hdr}")),
            "body must stay untouched when scope.body=false: {}",
            res.body
        );

        // 3. Non-allowlisted host: blind passthrough, client sees ORIGINAL upstream cert,
        //    placeholder is NOT replaced anywhere!
        let passthrough = https_via_proxy(
            proxy.local_addr(),
            "other.test",
            &proxy_auth,
            Arc::clone(&client_tls_sandbox_and_upstream),
            Some(&format!("Bearer {ph_hdr}")),
            &format!("payload={ph_hdr}"),
        )
        .await;
        assert_eq!(passthrough.status, StatusCode::OK);
        assert_eq!(
            passthrough.peer_leaf_der, other_leaf_der,
            "non-allowlisted host must be blind-passthrough with original upstream cert"
        );
        assert!(
            passthrough
                .body
                .contains(&format!("AUTH=Bearer {ph_hdr}\n"))
        );
        assert!(passthrough.body.contains(&format!("BODY=payload={ph_hdr}")));

        // 2. Opt-in body substitution (body=true) updates Content-Length accurately.
        let ph_body = generate_placeholder().unwrap();
        let secret_body = "sk-much-longer-real-body-secret-value-9876543210";
        proxy
            .update_sandbox_rules(
                job(1),
                vec![EgressSecretRule {
                    name: "hdr-and-body".into(),
                    env_name: None,
                    placeholder: ph_body.clone(),
                    value: secret_body.into(),
                    allow_hosts: vec![AllowHostPattern::parse("api.allowed.test").unwrap()],
                    scope: SecretInjectionScope {
                        headers: true,
                        body: true,
                        max_body_bytes: 1024,
                    },
                }],
            )
            .expect("update rules");

        let res_body = https_via_proxy(
            proxy.local_addr(),
            "api.allowed.test",
            &proxy_auth,
            client_tls_sandbox_and_upstream,
            Some(&format!("Bearer {ph_body}")),
            &format!("{{\"token\":\"{ph_body}\"}}"),
        )
        .await;
        assert_eq!(res_body.status, StatusCode::OK);
        let expected_body = format!("{{\"token\":\"{secret_body}\"}}");
        assert!(
            res_body
                .body
                .contains(&format!("AUTH=Bearer {secret_body}\n"))
        );
        assert!(
            res_body
                .body
                .contains(&format!("CONTENT_LEN={}\n", expected_body.len()))
        );
        assert!(res_body.body.contains(&format!("BODY={expected_body}")));

        let stats = proxy.stats();
        assert_eq!(stats.connect_mitm, 2);
        assert_eq!(stats.connect_passthrough, 1);
        assert_eq!(stats.header_substitutions, 2);
        assert_eq!(stats.body_substitutions, 1);
    });
}

#[test]
fn wildcard_allowlist_and_subdomain_boundaries() {
    block_on(async {
        let upstream_ca = EphemeralCa::generate().expect("upstream ca");
        let (sub_addr, sub_leaf_der) =
            spawn_tls_echo_server(&upstream_ca, "sub.allowed.test").await;
        let (deep_addr, deep_leaf_der) =
            spawn_tls_echo_server(&upstream_ca, "a.b.allowed.test").await;
        let (apex_addr, apex_leaf_der) = spawn_tls_echo_server(&upstream_ca, "allowed.test").await;

        let mut host_overrides = HashMap::new();
        host_overrides.insert("sub.allowed.test".to_owned(), sub_addr);
        host_overrides.insert("a.b.allowed.test".to_owned(), deep_addr);
        host_overrides.insert("allowed.test".to_owned(), apex_addr);

        let proxy = EgressProxyServer::start(EgressProxyConfig {
            allow_private_upstreams: true,
            extra_upstream_roots_der: vec![upstream_ca.ca_cert_der().to_vec()],
            host_overrides,
            ..EgressProxyConfig::default()
        })
        .expect("start proxy");

        let ph = generate_placeholder().unwrap();
        let secret = "wildcard-secret-value";
        let handle = proxy
            .register_sandbox(
                job(2),
                20,
                vec![EgressSecretRule {
                    name: "wild".into(),
                    env_name: None,
                    placeholder: ph.clone(),
                    value: secret.into(),
                    allow_hosts: vec![AllowHostPattern::parse("*.allowed.test").unwrap()],
                    scope: SecretInjectionScope::default(),
                }],
            )
            .expect("register");

        let client_tls =
            build_client_tls_config(&[handle.ca_cert_der(), upstream_ca.ca_cert_der()]);
        let auth = basic_auth_header(handle.proxy_token());

        // Single-label child matches -> MITM + secret substituted.
        let r_sub = https_via_proxy(
            proxy.local_addr(),
            "sub.allowed.test",
            &auth,
            Arc::clone(&client_tls),
            Some(&ph),
            "",
        )
        .await;
        assert_ne!(r_sub.peer_leaf_der, sub_leaf_der);
        assert!(r_sub.body.contains(&format!("AUTH={secret}\n")));

        // Deep subdomain does NOT match -> blind passthrough + no substitution.
        let r_deep = https_via_proxy(
            proxy.local_addr(),
            "a.b.allowed.test",
            &auth,
            Arc::clone(&client_tls),
            Some(&ph),
            "",
        )
        .await;
        assert_eq!(r_deep.peer_leaf_der, deep_leaf_der);
        assert!(r_deep.body.contains(&format!("AUTH={ph}\n")));

        // Apex domain does NOT match -> blind passthrough + no substitution.
        let r_apex = https_via_proxy(
            proxy.local_addr(),
            "allowed.test",
            &auth,
            client_tls,
            Some(&ph),
            "",
        )
        .await;
        assert_eq!(r_apex.peer_leaf_der, apex_leaf_der);
        assert!(r_apex.body.contains(&format!("AUTH={ph}\n")));
    });
}

#[test]
fn cross_sandbox_isolation_auth_and_live_rotation() {
    block_on(async {
        let upstream_ca = EphemeralCa::generate().expect("upstream ca");
        let (api_addr, _) = spawn_tls_echo_server(&upstream_ca, "api.allowed.test").await;

        let mut host_overrides = HashMap::new();
        host_overrides.insert("api.allowed.test".to_owned(), api_addr);

        let proxy = EgressProxyServer::start(EgressProxyConfig {
            allow_private_upstreams: true,
            extra_upstream_roots_der: vec![upstream_ca.ca_cert_der().to_vec()],
            host_overrides,
            ..EgressProxyConfig::default()
        })
        .expect("start proxy");

        let ph_a = generate_placeholder().unwrap();
        let ph_b = generate_placeholder().unwrap();
        let handle_a = proxy
            .register_sandbox(
                job(10),
                100,
                vec![EgressSecretRule {
                    name: "sec-a".into(),
                    env_name: Some("SEC_A".into()),
                    placeholder: ph_a.clone(),
                    value: "secret-alpha".into(),
                    allow_hosts: vec![AllowHostPattern::parse("api.allowed.test").unwrap()],
                    scope: SecretInjectionScope::default(),
                }],
            )
            .expect("register A");
        let handle_b = proxy
            .register_sandbox(
                job(11),
                200,
                vec![EgressSecretRule {
                    name: "sec-b".into(),
                    env_name: Some("SEC_B".into()),
                    placeholder: ph_b.clone(),
                    value: "secret-beta".into(),
                    allow_hosts: vec![AllowHostPattern::parse("api.allowed.test").unwrap()],
                    scope: SecretInjectionScope::default(),
                }],
            )
            .expect("register B");

        // Unauthenticated CONNECT -> 407 Proxy Authentication Required.
        let (code_noauth, head_noauth, _) =
            send_connect(proxy.local_addr(), "api.allowed.test", 443, None).await;
        assert_eq!(code_noauth, 407);
        assert!(
            head_noauth
                .to_ascii_lowercase()
                .contains("proxy-authenticate: basic realm=\"rvisor-egress\"")
        );

        // Wrong token -> 407.
        let (code_bad, _, _) = send_connect(
            proxy.local_addr(),
            "api.allowed.test",
            443,
            Some(&basic_auth_header("wrong-token")),
        )
        .await;
        assert_eq!(code_bad, 407);

        // Sandbox A token sending Sandbox B's placeholder MUST NOT trigger Sandbox B's secret!
        let tls_a = build_client_tls_config(&[handle_a.ca_cert_der()]);
        let auth_a = basic_auth_header(handle_a.proxy_token());
        let cross = https_via_proxy(
            proxy.local_addr(),
            "api.allowed.test",
            &auth_a,
            Arc::clone(&tls_a),
            Some(&ph_b),
            "",
        )
        .await;
        assert_eq!(cross.status, StatusCode::OK);
        assert!(
            cross.body.contains(&format!("AUTH={ph_b}\n")),
            "Sandbox A must never trigger Sandbox B's secret: {}",
            cross.body
        );
        assert!(!cross.body.contains("secret-beta"));

        // Live rotation via update_sandbox_rules preserves CA & token and injects new value.
        proxy
            .update_sandbox_rules(
                job(10),
                vec![EgressSecretRule {
                    name: "sec-a".into(),
                    env_name: Some("SEC_A".into()),
                    placeholder: ph_a.clone(),
                    value: "secret-alpha-rotated-v2".into(),
                    allow_hosts: vec![AllowHostPattern::parse("api.allowed.test").unwrap()],
                    scope: SecretInjectionScope::default(),
                }],
            )
            .expect("rotate A");
        let rotated = https_via_proxy(
            proxy.local_addr(),
            "api.allowed.test",
            &auth_a,
            tls_a,
            Some(&ph_a),
            "",
        )
        .await;
        assert!(rotated.body.contains("AUTH=secret-alpha-rotated-v2\n"));

        // After unregister_sandbox, Sandbox B's token is immediately rejected with 407.
        assert!(proxy.unregister_sandbox(job(11)));
        let (code_revoked, _, _) = send_connect(
            proxy.local_addr(),
            "api.allowed.test",
            443,
            Some(&basic_auth_header(handle_b.proxy_token())),
        )
        .await;
        assert_eq!(code_revoked, 407);
        assert!(proxy.stats().auth_failures >= 3);
    });
}

#[test]
fn ssrf_protection_blocks_loopback_and_imds() {
    block_on(async {
        let proxy = EgressProxyServer::start(EgressProxyConfig {
            allow_private_upstreams: false,
            ..EgressProxyConfig::default()
        })
        .expect("start proxy");

        let handle = proxy
            .register_sandbox(job(30), 30, Vec::new())
            .expect("register");
        let auth = basic_auth_header(handle.proxy_token());

        // Loopback CONNECT -> 403 Forbidden.
        let (code_lo, _, _) = send_connect(proxy.local_addr(), "127.0.0.1", 80, Some(&auth)).await;
        assert_eq!(code_lo, 403);

        // Cloud IMDS link-local CONNECT -> 403 Forbidden.
        let (code_imds, _, _) =
            send_connect(proxy.local_addr(), "169.254.169.254", 80, Some(&auth)).await;
        assert_eq!(code_imds, 403);

        // Plaintext HTTP to IMDS -> 403 Forbidden.
        let (status_http, _) =
            plain_http_via_proxy(proxy.local_addr(), "169.254.169.254", Some(&auth), None, "")
                .await;
        assert_eq!(status_http, StatusCode::FORBIDDEN);

        assert_eq!(proxy.stats().ssrf_blocked, 3);
    });
}

#[test]
fn body_substitution_enforces_max_body_bytes_413() {
    block_on(async {
        let upstream_ca = EphemeralCa::generate().expect("upstream ca");
        let (api_addr, _) = spawn_tls_echo_server(&upstream_ca, "api.allowed.test").await;
        let mut host_overrides = HashMap::new();
        host_overrides.insert("api.allowed.test".to_owned(), api_addr);

        let proxy = EgressProxyServer::start(EgressProxyConfig {
            allow_private_upstreams: true,
            extra_upstream_roots_der: vec![upstream_ca.ca_cert_der().to_vec()],
            host_overrides,
            ..EgressProxyConfig::default()
        })
        .expect("start proxy");

        let ph = generate_placeholder().unwrap();
        let handle = proxy
            .register_sandbox(
                job(40),
                40,
                vec![EgressSecretRule {
                    name: "small-body".into(),
                    env_name: None,
                    placeholder: ph.clone(),
                    value: "secret-val".into(),
                    allow_hosts: vec![AllowHostPattern::parse("api.allowed.test").unwrap()],
                    scope: SecretInjectionScope {
                        headers: true,
                        body: true,
                        max_body_bytes: 32,
                    },
                }],
            )
            .expect("register");

        let client_tls = build_client_tls_config(&[handle.ca_cert_der()]);
        let auth = basic_auth_header(handle.proxy_token());
        let oversized = "x".repeat(64);
        let res = https_via_proxy(
            proxy.local_addr(),
            "api.allowed.test",
            &auth,
            client_tls,
            Some(&ph),
            &oversized,
        )
        .await;
        assert_eq!(res.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(proxy.stats().body_too_large, 1);
    });
}

#[test]
fn plaintext_http_proxy_substitution_allowlisted_vs_non_allowlisted() {
    block_on(async {
        let allowed_addr = spawn_plain_echo_server().await;
        let other_addr = spawn_plain_echo_server().await;

        let mut host_overrides = HashMap::new();
        host_overrides.insert("plain.allowed.test".to_owned(), allowed_addr);
        host_overrides.insert("plain.other.test".to_owned(), other_addr);

        let proxy = EgressProxyServer::start(EgressProxyConfig {
            allow_private_upstreams: true,
            host_overrides,
            ..EgressProxyConfig::default()
        })
        .expect("start proxy");

        let ph = generate_placeholder().unwrap();
        let secret = "plain-http-secret-777";
        let handle = proxy
            .register_sandbox(
                job(50),
                50,
                vec![EgressSecretRule {
                    name: "plain-sec".into(),
                    env_name: Some("PLAIN_KEY".into()),
                    placeholder: ph.clone(),
                    value: secret.into(),
                    allow_hosts: vec![AllowHostPattern::parse("plain.allowed.test").unwrap()],
                    scope: SecretInjectionScope::default(),
                }],
            )
            .expect("register");
        let auth = basic_auth_header(handle.proxy_token());

        // Unauthenticated plaintext HTTP -> 407.
        let (unauth_status, _) =
            plain_http_via_proxy(proxy.local_addr(), "plain.allowed.test", None, None, "").await;
        assert_eq!(unauth_status, StatusCode::PROXY_AUTHENTICATION_REQUIRED);

        // Allowlisted host -> substituted and Proxy-Authorization stripped.
        let (st_ok, body_ok) = plain_http_via_proxy(
            proxy.local_addr(),
            "plain.allowed.test",
            Some(&auth),
            Some(&format!("Bearer {ph}")),
            "hello",
        )
        .await;
        assert_eq!(st_ok, StatusCode::OK);
        assert!(body_ok.contains(&format!("AUTH=Bearer {secret}\n")));
        assert!(body_ok.contains("PROXY_AUTH=\n"));

        // Non-allowlisted host -> forwarded untouched with ZERO substitution.
        let (st_other, body_other) = plain_http_via_proxy(
            proxy.local_addr(),
            "plain.other.test",
            Some(&auth),
            Some(&format!("Bearer {ph}")),
            "hello",
        )
        .await;
        assert_eq!(st_other, StatusCode::OK);
        assert!(body_other.contains(&format!("AUTH=Bearer {ph}\n")));
        assert!(!body_other.contains(secret));
        assert_eq!(proxy.stats().http_forwarded, 2);
    });
}

#[test]
fn guest_env_exports_proxy_ca_and_placeholders_and_debug_redacts_secrets() {
    let proxy = EgressProxyServer::start(EgressProxyConfig {
        handshake_timeout: Duration::from_secs(3),
        connect_timeout: Duration::from_secs(3),
        ..EgressProxyConfig::default()
    })
    .expect("start proxy");

    let ph = generate_placeholder().unwrap();
    let real_secret = "super-confidential-api-key-do-not-log";
    let rule = EgressSecretRule {
        name: "api".into(),
        env_name: Some("MY_API_KEY".into()),
        placeholder: ph.clone(),
        value: real_secret.into(),
        allow_hosts: vec![AllowHostPattern::parse("api.allowed.test").unwrap()],
        scope: SecretInjectionScope::default(),
    };
    let rule_dbg = format!("{rule:?}");
    assert!(!rule_dbg.contains(real_secret));

    let handle = proxy
        .register_sandbox(job(60), 60, vec![rule])
        .expect("register");
    let handle_dbg = format!("{handle:?}");
    assert!(!handle_dbg.contains(handle.proxy_token()));
    assert!(!handle_dbg.contains(real_secret));

    let env = handle.guest_env(proxy.local_addr(), "/etc/rvisor/ca.pem");
    let expected_url = handle.proxy_url(proxy.local_addr());
    for key in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy"] {
        assert!(
            env.contains(&(key.to_owned(), expected_url.clone())),
            "missing {key} in guest_env"
        );
    }
    for key in ["SSL_CERT_FILE", "REQUESTS_CA_BUNDLE", "NODE_EXTRA_CA_CERTS"] {
        assert!(
            env.contains(&(key.to_owned(), "/etc/rvisor/ca.pem".to_owned())),
            "missing {key} in guest_env"
        );
    }
    assert!(env.contains(&("MY_API_KEY".to_owned(), ph)));
    assert!(!env.iter().any(|(_, v)| v.contains(real_secret)));
}

#[test]
fn domain_fronting_mismatched_host_rejected_without_injecting_secret() {
    block_on(async {
        let upstream_ca = EphemeralCa::generate().expect("upstream ca");
        let (tls_addr, _) = spawn_tls_echo_server(&upstream_ca, "api.allowed.test").await;
        let plain_addr = spawn_plain_echo_server().await;

        let mut host_overrides = HashMap::new();
        host_overrides.insert("api.allowed.test".to_owned(), tls_addr);
        host_overrides.insert("plain.allowed.test".to_owned(), plain_addr);

        let proxy = EgressProxyServer::start(EgressProxyConfig {
            allow_private_upstreams: true,
            extra_upstream_roots_der: vec![upstream_ca.ca_cert_der().to_vec()],
            host_overrides,
            handshake_timeout: Duration::from_secs(3),
            connect_timeout: Duration::from_secs(3),
            ..EgressProxyConfig::default()
        })
        .expect("start proxy");

        let ph = generate_placeholder().unwrap();
        let secret = "sk-fronting-must-not-leak";
        let handle = proxy
            .register_sandbox(
                job(70),
                70,
                vec![EgressSecretRule {
                    name: "api".into(),
                    env_name: None,
                    placeholder: ph.clone(),
                    value: secret.into(),
                    allow_hosts: vec![
                        AllowHostPattern::parse("api.allowed.test").unwrap(),
                        AllowHostPattern::parse("plain.allowed.test").unwrap(),
                    ],
                    scope: SecretInjectionScope::default(),
                }],
            )
            .expect("register");
        let auth = basic_auth_header(handle.proxy_token());

        // 1. MITM tunnel to api.allowed.test with mismatched Host: attacker.cdn.test -> 403 Forbidden.
        let (code, head, stream) =
            send_connect(proxy.local_addr(), "api.allowed.test", 443, Some(&auth)).await;
        assert_eq!(code, 200, "CONNECT failed: {head}");
        let connector = TlsConnector::from(build_client_tls_config(&[handle.ca_cert_der()]));
        let tls_stream = connector
            .connect(
                ServerName::try_from("api.allowed.test".to_owned()).unwrap(),
                stream,
            )
            .await
            .expect("MITM TLS handshake");
        let (mut sender, conn) = h1_client::handshake(TokioIo::new(tls_stream))
            .await
            .expect("h1 over MITM");
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let fronted_req = Request::builder()
            .method(Method::POST)
            .uri("/v1/echo")
            .header(header::HOST, "attacker.cdn.test")
            .header(header::AUTHORIZATION, format!("Bearer {ph}"))
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = sender
            .send_request(fronted_req)
            .await
            .expect("send fronted");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(!String::from_utf8_lossy(&body).contains(secret));

        // 2. Plaintext HTTP proxy with mismatched Host: attacker.cdn.test -> 403 Forbidden.
        let plain_stream = TcpStream::connect(proxy.local_addr()).await.unwrap();
        let (mut plain_sender, plain_conn) = h1_client::handshake(TokioIo::new(plain_stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = plain_conn.await;
        });
        let plain_fronted = Request::builder()
            .method(Method::POST)
            .uri("http://plain.allowed.test/v1/echo")
            .header(header::HOST, "attacker.cdn.test")
            .header(header::PROXY_AUTHORIZATION, &auth)
            .header(header::AUTHORIZATION, format!("Bearer {ph}"))
            .body(Full::new(Bytes::new()))
            .unwrap();
        let plain_resp = plain_sender.send_request(plain_fronted).await.unwrap();
        assert_eq!(plain_resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(proxy.stats().header_substitutions, 0);
    });
}

#[test]
fn connect_tunnel_retains_active_connection_permit_until_closed() {
    block_on(async {
        let upstream_ca = EphemeralCa::generate().expect("upstream ca");
        let (other_addr, _) = spawn_tls_echo_server(&upstream_ca, "other.test").await;
        let mut host_overrides = HashMap::new();
        host_overrides.insert("other.test".to_owned(), other_addr);

        let proxy = EgressProxyServer::start(EgressProxyConfig {
            allow_private_upstreams: true,
            max_connections: 1,
            host_overrides,
            handshake_timeout: Duration::from_secs(3),
            connect_timeout: Duration::from_secs(3),
            ..EgressProxyConfig::default()
        })
        .expect("start proxy");

        let ph = generate_placeholder().unwrap();
        let handle = proxy
            .register_sandbox(
                job(71),
                71,
                vec![EgressSecretRule {
                    name: "api".into(),
                    env_name: None,
                    placeholder: ph,
                    value: "sk-permit-test".into(),
                    allow_hosts: vec![AllowHostPattern::parse("api.allowed.test").unwrap()],
                    scope: SecretInjectionScope::default(),
                }],
            )
            .expect("register");
        let auth = basic_auth_header(handle.proxy_token());

        // Open a blind passthrough CONNECT tunnel and keep it open.
        let (code, head, stream) =
            send_connect(proxy.local_addr(), "other.test", 443, Some(&auth)).await;
        assert_eq!(code, 200, "CONNECT failed: {head}");

        // Wait briefly for hyper's HTTP/1.1 upgrade future to hand off the stream;
        // active_connections MUST remain 1 while the tunnel is open.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(proxy.stats().active_connections, 1);

        drop(stream);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while proxy.stats().active_connections != 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "active_connections did not drop to 0 after tunnel close"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
}
