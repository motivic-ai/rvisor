#![forbid(unsafe_code)]

//! Option A vs Option B Secrets & Switch-Hosted MITM Benchmark (`#2896`).
//!
//! Compares two architectures in one invocation on the same machine:
//! - **Option A (always-on switch MITM + SVID fetch)**: every sandbox spawn performs
//!   a TLS 1.3 SVID secret-fetch RPC + per-sandbox ECDSA P-256 CA generation + Unix-socket
//!   proxy registration; non-allowlisted HTTPS egress traverses the switch proxy via
//!   blind `CONNECT` passthrough.
//! - **Option B (sealed `env_secrets` in `SpawnItem` + opt-in MITM)**: sandboxes without
//!   secrets pay zero setup and use direct TLS; `env_secrets`-only sandboxes unseal
//!   ChaCha20-Poly1305 AEAD in-memory + parse JSON (no CA keygen, no proxy registration,
//!   direct TLS); only sandboxes with `egress_secrets` register with the switch MITM proxy.
//!
//! Run in release mode:
//! ```sh
//! cargo bench -p rvisor-worker-switch --bench secrets_mitm_ab_bench
//! ```

use std::collections::HashMap;
use std::convert::Infallible;
use std::hint::black_box;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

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
use rvisor_common::{base64, json};
use rvisor_protocol::JobId;
use rvisor_worker_switch::{
    AEAD_KEY_LEN, AEAD_NONCE_LEN, AdminRuleSpec, DEFAULT_EGRESS_PROXY_GATEWAY_IP,
    EgressProxyAdminClient, EgressProxyAdminServer, EgressProxyConfig, EgressProxyServer,
    EphemeralCa, PROXY_AUTH_USERNAME, SecretInjectionScope, aead_open, aead_seal,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const TRIALS: usize = 3;
const SPAWN_SANDBOXES_PER_TRIAL: usize = 200;
const REQUESTS_PER_TRIAL: usize = 200;
const SCALE_SANDBOXES: usize = 1_000;
const COLD_MINT_HOSTS: usize = REQUESTS_PER_TRIAL;

const ALLOWLIST_HOST: &str = "api.openai.com";
const PASSTHROUGH_HOST: &str = "cdn.example.com";
const COLD_WILDCARD: &str = "*.cold.example.com";
const SVID_RESOLVER_HOST: &str = "svid.rvisor.internal";

#[derive(Clone, Copy)]
struct TrialStats {
    p50_us: f64,
    p99_us: f64,
    mean_us: f64,
    ops_per_sec: f64,
}

const ZERO_TRIAL: TrialStats = TrialStats {
    p50_us: 0.0,
    p99_us: 0.0,
    mean_us: 0.0,
    ops_per_sec: 0.0,
};

fn summarize_samples_us(samples_us: &mut [f64], total_secs: f64) -> TrialStats {
    samples_us.sort_by(|a, b| a.total_cmp(b));
    let n = samples_us.len();
    let p50_us = samples_us[(n * 50) / 100];
    let p99_us = samples_us[((n * 99) / 100).min(n - 1)];
    let mean_us = samples_us.iter().sum::<f64>() / n as f64;
    let ops_per_sec = n as f64 / total_secs;
    TrialStats {
        p50_us,
        p99_us,
        mean_us,
        ops_per_sec,
    }
}

fn median_min_max(mut vals: [f64; TRIALS]) -> (f64, f64, f64) {
    vals.sort_by(|a, b| a.total_cmp(b));
    (vals[1], vals[0], vals[TRIALS - 1])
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

fn read_linux_vm_rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kib);
        }
    }
    None
}

async fn echo_handler(req: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
    let _body = req.into_body().collect().await;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from_static(br#"{"ok":true}"#)))
        .expect("valid response"))
}

async fn svid_resolver_handler(
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let _body = req.into_body().collect().await;
    static PAYLOAD: &[u8] = br#"{"secrets":[{"name":"openai","value":"sk-svid-resolved-0001"},{"name":"stripe","value":"rk-svid-resolved-0002"},{"name":"github","value":"ghp-svid-resolved-0003"},{"name":"db","value":"pg-svid-resolved-0004"}]}"#;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from_static(PAYLOAD)))
        .expect("valid svid response"))
}

async fn spawn_tls_server<F, Fut>(ca: &EphemeralCa, leaf_host: &str, handler: F) -> SocketAddr
where
    F: Fn(Request<Incoming>) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Response<Full<Bytes>>, Infallible>> + Send + 'static,
{
    let leaf = ca.issue_leaf(leaf_host).expect("issue leaf cert");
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
        .expect("valid ServerConfig");
    server_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(server_cfg));

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind tls server");
    let addr = listener.local_addr().expect("tls server local_addr");

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let _ = stream.set_nodelay(true);
            let acceptor = acceptor.clone();
            let handler = handler.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(stream).await else {
                    return;
                };
                let _ = h1_server::Builder::new()
                    .serve_connection(TokioIo::new(tls), service_fn(handler))
                    .await;
            });
        }
    });

    addr
}

async fn svid_tls_fetch(addr: SocketAddr, connector: &TlsConnector) {
    let tcp = TcpStream::connect(addr).await.expect("connect svid");
    let _ = tcp.set_nodelay(true);
    let server_name = ServerName::try_from(SVID_RESOLVER_HOST.to_owned()).expect("server name");
    let tls = connector
        .connect(server_name, tcp)
        .await
        .expect("svid tls handshake");
    let (mut sender, conn) = h1_client::handshake(TokioIo::new(tls))
        .await
        .expect("svid h1 handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(Method::GET)
        .uri("/v1/svid/secrets")
        .header(header::HOST, SVID_RESOLVER_HOST)
        .body(Full::new(Bytes::new()))
        .expect("svid req");
    let resp = sender.send_request(req).await.expect("svid send");
    let body = resp
        .into_body()
        .collect()
        .await
        .expect("svid body")
        .to_bytes();
    let parsed = json::parse_slice(&body, 64 * 1024).expect("parse svid json");
    black_box(parsed);
}

async fn send_connect(proxy_addr: SocketAddr, target_host: &str, proxy_auth: &str) -> TcpStream {
    let mut stream = TcpStream::connect(proxy_addr).await.expect("connect proxy");
    let _ = stream.set_nodelay(true);
    let req = format!(
        "CONNECT {target_host}:443 HTTP/1.1\r\nHost: {target_host}:443\r\nProxy-Authorization: {proxy_auth}\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .await
        .expect("write CONNECT");

    let mut resp_bytes = Vec::with_capacity(128);
    let mut byte = [0u8; 1];
    while !resp_bytes.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).await.expect("read CONNECT");
        assert!(n > 0, "proxy closed during CONNECT");
        resp_bytes.push(byte[0]);
    }
    assert!(
        resp_bytes.starts_with(b"HTTP/1.1 200"),
        "CONNECT failed: {}",
        String::from_utf8_lossy(&resp_bytes)
    );
    stream
}

async fn open_direct_h1(
    addr: SocketAddr,
    host: &str,
    connector: &TlsConnector,
) -> h1_client::SendRequest<Full<Bytes>> {
    let tcp = TcpStream::connect(addr).await.expect("direct tcp connect");
    let _ = tcp.set_nodelay(true);
    let server_name = ServerName::try_from(host.to_owned()).expect("server name");
    let tls = connector
        .connect(server_name, tcp)
        .await
        .expect("direct tls handshake");
    let (sender, conn) = h1_client::handshake(TokioIo::new(tls))
        .await
        .expect("direct h1 handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    sender
}

async fn open_proxy_h1(
    proxy_addr: SocketAddr,
    host: &str,
    proxy_auth: &str,
    connector: &TlsConnector,
) -> h1_client::SendRequest<Full<Bytes>> {
    let stream = send_connect(proxy_addr, host, proxy_auth).await;
    let server_name = ServerName::try_from(host.to_owned()).expect("server name");
    let tls = connector
        .connect(server_name, stream)
        .await
        .expect("proxy tls handshake");
    let (sender, conn) = h1_client::handshake(TokioIo::new(tls))
        .await
        .expect("proxy h1 handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    sender
}

async fn send_one_http_request(
    sender: &mut h1_client::SendRequest<Full<Bytes>>,
    host: &str,
    auth_header: &str,
    body: Bytes,
) {
    sender.ready().await.expect("sender ready");
    let method = if body.is_empty() {
        Method::GET
    } else {
        Method::POST
    };
    let req = Request::builder()
        .method(method)
        .uri("/v1/chat/completions")
        .header(header::HOST, host)
        .header(header::AUTHORIZATION, auth_header)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(body))
        .expect("build request");
    let resp = sender.send_request(req).await.expect("send request");
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("read body")
        .to_bytes();
    black_box(bytes);
}

fn sample_rules(include_body_scope: bool, allow_host: &str) -> Vec<AdminRuleSpec> {
    vec![AdminRuleSpec {
        name: "openai".to_owned(),
        env_name: Some("OPENAI_API_KEY".to_owned()),
        placeholder: None,
        value: "sk-bench-real-upstream-secret-0123456789abcdef".to_owned(),
        allow_hosts: vec![allow_host.to_owned()],
        scope: Some(SecretInjectionScope {
            headers: true,
            body: include_body_scope,
            max_body_bytes: 64 * 1024,
        }),
    }]
}

fn build_4kib_json_payload(placeholder: &str) -> Bytes {
    let mut payload = format!(r#"{{"api_key":"{placeholder}","padding":""#);
    while payload.len() < 4094 {
        payload.push('x');
    }
    payload.push_str(r#""}"#);
    Bytes::from(payload)
}

fn print_trial_summary(label: &str, trials: &[TrialStats; TRIALS]) {
    let (p50_med, p50_min, p50_max) =
        median_min_max([trials[0].p50_us, trials[1].p50_us, trials[2].p50_us]);
    let (p99_med, _, _) = median_min_max([trials[0].p99_us, trials[1].p99_us, trials[2].p99_us]);
    let (mean_med, _, _) =
        median_min_max([trials[0].mean_us, trials[1].mean_us, trials[2].mean_us]);
    let (rps_med, _, _) = median_min_max([
        trials[0].ops_per_sec,
        trials[1].ops_per_sec,
        trials[2].ops_per_sec,
    ]);
    println!(
        "  {label:<44} p50={p50_med:8.1} us (min={p50_min:6.1}, max={p50_max:6.1})  p99={p99_med:8.1} us  mean={mean_med:8.1} us  rate={rps_med:9.1}/s"
    );
}

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("build benchmark tokio runtime");

    rt.block_on(async {
        let upstream_ca = EphemeralCa::generate().expect("generate upstream CA");
        let allow_addr = spawn_tls_server(&upstream_ca, ALLOWLIST_HOST, echo_handler).await;
        let pass_addr = spawn_tls_server(&upstream_ca, PASSTHROUGH_HOST, echo_handler).await;
        let cold_addr = spawn_tls_server(&upstream_ca, COLD_WILDCARD, echo_handler).await;
        let svid_addr = spawn_tls_server(&upstream_ca, SVID_RESOLVER_HOST, svid_resolver_handler).await;

        let mut host_overrides = HashMap::new();
        host_overrides.insert(ALLOWLIST_HOST.to_owned(), allow_addr);
        host_overrides.insert(PASSTHROUGH_HOST.to_owned(), pass_addr);
        for i in 0..COLD_MINT_HOSTS {
            host_overrides.insert(format!("host-{i}.cold.example.com"), cold_addr);
        }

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
        let sock_path = dir.path().join("bench-admin.sock");
        let mut admin = EgressProxyAdminServer::start(
            &sock_path,
            Arc::clone(&proxy),
            DEFAULT_EGRESS_PROXY_GATEWAY_IP,
        )
        .expect("start admin server");
        let admin_client = EgressProxyAdminClient::connect(&sock_path);

        let upstream_tls_connector =
            TlsConnector::from(build_client_tls_config(&[upstream_ca.ca_cert_der()]));

        // Sealed env_secrets blob for Option B (4 secrets sealed with ChaCha20-Poly1305 AEAD).
        let seal_key = [0x5Au8; AEAD_KEY_LEN];
        let seal_nonce = [0x11u8; AEAD_NONCE_LEN];
        let seal_aad = b"rvisor-spawn-item-env-secrets-v1";
        let env_secrets_plaintext = br#"{"OPENAI_API_KEY":"sk-env-0001","STRIPE_KEY":"rk-env-0002","GITHUB_TOKEN":"ghp-env-0003","DATABASE_URL":"postgres://user:pw@db/app"}"#;
        let (sealed_ct, sealed_tag) =
            aead_seal(&seal_key, &seal_nonce, seal_aad, env_secrets_plaintext);

        println!("=== Option A vs Option B Secrets & Switch-Hosted MITM Benchmark (#2896) ===");
        println!(
            "config: trials={TRIALS} spawn_n={SPAWN_SANDBOXES_PER_TRIAL} req_n={REQUESTS_PER_TRIAL} scale_n={SCALE_SANDBOXES}"
        );
        println!();

        // ====================================================================
        // Bench 1: Per-sandbox spawn setup latency
        // ====================================================================
        println!("--- Bench 1: Per-sandbox spawn setup latency ({TRIALS} trials x {SPAWN_SANDBOXES_PER_TRIAL} sandboxes) ---");
        let rules_opt = sample_rules(false, ALLOWLIST_HOST);

        let mut opt_a_trials = [ZERO_TRIAL; TRIALS];
        let mut opt_b_env_trials = [ZERO_TRIAL; TRIALS];
        let mut opt_b_egress_trials = [ZERO_TRIAL; TRIALS];

        for t in 0..TRIALS {
            // Option A: every sandbox does SVID TLS fetch + admin RPC register_sandbox (CA keygen).
            let mut samples = Vec::with_capacity(SPAWN_SANDBOXES_PER_TRIAL);
            let t0 = Instant::now();
            for i in 0..SPAWN_SANDBOXES_PER_TRIAL {
                let job_id = JobId::new(1, (t * 10_000 + i + 1) as u64);
                let s0 = Instant::now();
                svid_tls_fetch(svid_addr, &upstream_tls_connector).await;
                let reg = admin_client
                    .register_sandbox(job_id, 1, None, &rules_opt)
                    .expect("opt A register");
                black_box(reg);
                samples.push(s0.elapsed().as_secs_f64() * 1e6);
            }
            opt_a_trials[t] = summarize_samples_us(&mut samples, t0.elapsed().as_secs_f64());
            for i in 0..SPAWN_SANDBOXES_PER_TRIAL {
                let job_id = JobId::new(1, (t * 10_000 + i + 1) as u64);
                admin_client.unregister_sandbox(job_id).expect("unregister opt A");
            }

            // Option B (env_secrets-only): AEAD unseal + bounded JSON parse.
            let mut env_samples = Vec::with_capacity(SPAWN_SANDBOXES_PER_TRIAL);
            let t0 = Instant::now();
            for _ in 0..SPAWN_SANDBOXES_PER_TRIAL {
                let s0 = Instant::now();
                let pt = aead_open(&seal_key, &seal_nonce, seal_aad, &sealed_ct, &sealed_tag)
                    .expect("aead open");
                let parsed = json::parse_slice(&pt, 64 * 1024).expect("parse env secrets");
                black_box(parsed);
                env_samples.push(s0.elapsed().as_secs_f64() * 1e6);
            }
            opt_b_env_trials[t] = summarize_samples_us(&mut env_samples, t0.elapsed().as_secs_f64());

            // Option B (egress_secrets opt-in): admin RPC register_sandbox only (secrets arrived in SpawnItem).
            let mut eg_samples = Vec::with_capacity(SPAWN_SANDBOXES_PER_TRIAL);
            let t0 = Instant::now();
            for i in 0..SPAWN_SANDBOXES_PER_TRIAL {
                let job_id = JobId::new(2, (t * 10_000 + i + 1) as u64);
                let s0 = Instant::now();
                let reg = admin_client
                    .register_sandbox(job_id, 1, None, &rules_opt)
                    .expect("opt B egress register");
                black_box(reg);
                eg_samples.push(s0.elapsed().as_secs_f64() * 1e6);
            }
            opt_b_egress_trials[t] = summarize_samples_us(&mut eg_samples, t0.elapsed().as_secs_f64());
            for i in 0..SPAWN_SANDBOXES_PER_TRIAL {
                let job_id = JobId::new(2, (t * 10_000 + i + 1) as u64);
                admin_client
                    .unregister_sandbox(job_id)
                    .expect("unregister opt B egress");
            }
        }

        print_trial_summary("Option A (always-on SVID + MITM register)", &opt_a_trials);
        println!(
            "  {:<44} p50={:8.1} us (min={:6.1}, max={:6.1})  p99={:8.1} us  mean={:8.1} us  rate=      inf/s",
            "Option B (no secrets: no-op)", 0.0, 0.0, 0.0, 0.0, 0.0
        );
        print_trial_summary("Option B (env_secrets: AEAD + JSON)", &opt_b_env_trials);
        print_trial_summary("Option B (egress_secrets: MITM register)", &opt_b_egress_trials);

        let opt_a_mean = median_min_max([
            opt_a_trials[0].mean_us,
            opt_a_trials[1].mean_us,
            opt_a_trials[2].mean_us,
        ])
        .0;
        let opt_b_env_mean = median_min_max([
            opt_b_env_trials[0].mean_us,
            opt_b_env_trials[1].mean_us,
            opt_b_env_trials[2].mean_us,
        ])
        .0;
        let opt_b_eg_mean = median_min_max([
            opt_b_egress_trials[0].mean_us,
            opt_b_egress_trials[1].mean_us,
            opt_b_egress_trials[2].mean_us,
        ])
        .0;
        // Fleet-weighted mix: 70% no secrets, 20% env_secrets-only, 10% egress_secrets.
        let fleet_opt_a_us = opt_a_mean;
        let fleet_opt_b_us = 0.70 * 0.0 + 0.20 * opt_b_env_mean + 0.10 * opt_b_eg_mean;
        println!(
            "  Fleet-weighted spawn overhead (70/20/10 mix): Option A = {fleet_opt_a_us:.1} us/sandbox vs Option B = {fleet_opt_b_us:.1} us/sandbox ({:.2}x reduction)",
            fleet_opt_a_us / fleet_opt_b_us.max(0.001)
        );
        println!();

        // ====================================================================
        // Bench 2: HTTPS egress request latency & throughput
        // ====================================================================
        println!("--- Bench 2: HTTPS egress request latency & throughput ({TRIALS} trials x {REQUESTS_PER_TRIAL} reqs) ---");

        let hdr_job = JobId::new(3, 1);
        let hdr_reg = admin_client
            .register_sandbox(hdr_job, 1, None, &sample_rules(false, ALLOWLIST_HOST))
            .expect("register header-only sandbox");
        let hdr_ca_der = decode_pem_cert_der(&hdr_reg.ca_cert_pem);
        let hdr_tls_conn = TlsConnector::from(build_client_tls_config(&[&hdr_ca_der]));
        let hdr_proxy_auth = basic_auth_header(&hdr_reg.proxy_token);
        let hdr_placeholder = hdr_reg
            .guest_env
            .iter()
            .find(|(k, _)| k == "OPENAI_API_KEY")
            .map(|(_, v)| v.clone())
            .expect("placeholder");

        let body_job = JobId::new(3, 2);
        let body_reg = admin_client
            .register_sandbox(body_job, 1, None, &sample_rules(true, ALLOWLIST_HOST))
            .expect("register header+body sandbox");
        let body_ca_der = decode_pem_cert_der(&body_reg.ca_cert_pem);
        let body_tls_conn = TlsConnector::from(build_client_tls_config(&[&body_ca_der]));
        let body_proxy_auth = basic_auth_header(&body_reg.proxy_token);
        let body_placeholder = body_reg
            .guest_env
            .iter()
            .find(|(k, _)| k == "OPENAI_API_KEY")
            .map(|(_, v)| v.clone())
            .expect("body placeholder");
        let body_4k = build_4kib_json_payload(&body_placeholder);

        // Warm leaf cert cache for ALLOWLIST_HOST before timing warm MITM.
        {
            let mut s = open_proxy_h1(proxy.local_addr(), ALLOWLIST_HOST, &hdr_proxy_auth, &hdr_tls_conn).await;
            send_one_http_request(&mut s, ALLOWLIST_HOST, &format!("Bearer {hdr_placeholder}"), Bytes::new()).await;
            let mut sb = open_proxy_h1(proxy.local_addr(), ALLOWLIST_HOST, &body_proxy_auth, &body_tls_conn).await;
            send_one_http_request(&mut sb, ALLOWLIST_HOST, &format!("Bearer {body_placeholder}"), body_4k.clone()).await;
        }

        let mut direct_warm = [ZERO_TRIAL; TRIALS];
        let mut direct_fresh = [ZERO_TRIAL; TRIALS];
        let mut pass_warm = [ZERO_TRIAL; TRIALS];
        let mut pass_fresh = [ZERO_TRIAL; TRIALS];
        let mut mitm_hdr_warm = [ZERO_TRIAL; TRIALS];
        let mut mitm_hdr_fresh_warm_leaf = [ZERO_TRIAL; TRIALS];
        let mut mitm_hdr_cold_leaf = [ZERO_TRIAL; TRIALS];
        let mut mitm_body_warm = [ZERO_TRIAL; TRIALS];
        let mut mitm_body_fresh = [ZERO_TRIAL; TRIALS];

        let direct_auth = "Bearer sk-direct-secret";
        let hdr_auth = format!("Bearer {hdr_placeholder}");
        let body_auth = format!("Bearer {body_placeholder}");

        for t in 0..TRIALS {
            // 2a. Direct TLS (warm keep-alive)
            let mut sender = open_direct_h1(allow_addr, ALLOWLIST_HOST, &upstream_tls_connector).await;
            let mut samples = Vec::with_capacity(REQUESTS_PER_TRIAL);
            let t0 = Instant::now();
            for _ in 0..REQUESTS_PER_TRIAL {
                let s0 = Instant::now();
                send_one_http_request(&mut sender, ALLOWLIST_HOST, direct_auth, Bytes::new()).await;
                samples.push(s0.elapsed().as_secs_f64() * 1e6);
            }
            direct_warm[t] = summarize_samples_us(&mut samples, t0.elapsed().as_secs_f64());

            // 2b. Direct TLS (fresh TCP+TLS per req)
            let mut samples = Vec::with_capacity(REQUESTS_PER_TRIAL);
            let t0 = Instant::now();
            for _ in 0..REQUESTS_PER_TRIAL {
                let s0 = Instant::now();
                let mut s = open_direct_h1(allow_addr, ALLOWLIST_HOST, &upstream_tls_connector).await;
                send_one_http_request(&mut s, ALLOWLIST_HOST, direct_auth, Bytes::new()).await;
                samples.push(s0.elapsed().as_secs_f64() * 1e6);
            }
            direct_fresh[t] = summarize_samples_us(&mut samples, t0.elapsed().as_secs_f64());

            // 2c. Switch blind passthrough (warm keep-alive)
            let mut sender = open_proxy_h1(
                proxy.local_addr(),
                PASSTHROUGH_HOST,
                &hdr_proxy_auth,
                &upstream_tls_connector,
            )
            .await;
            let mut samples = Vec::with_capacity(REQUESTS_PER_TRIAL);
            let t0 = Instant::now();
            for _ in 0..REQUESTS_PER_TRIAL {
                let s0 = Instant::now();
                send_one_http_request(&mut sender, PASSTHROUGH_HOST, direct_auth, Bytes::new()).await;
                samples.push(s0.elapsed().as_secs_f64() * 1e6);
            }
            pass_warm[t] = summarize_samples_us(&mut samples, t0.elapsed().as_secs_f64());

            // 2d. Switch blind passthrough (fresh CONNECT+TLS per req)
            let mut samples = Vec::with_capacity(REQUESTS_PER_TRIAL);
            let t0 = Instant::now();
            for _ in 0..REQUESTS_PER_TRIAL {
                let s0 = Instant::now();
                let mut s = open_proxy_h1(
                    proxy.local_addr(),
                    PASSTHROUGH_HOST,
                    &hdr_proxy_auth,
                    &upstream_tls_connector,
                )
                .await;
                send_one_http_request(&mut s, PASSTHROUGH_HOST, direct_auth, Bytes::new()).await;
                samples.push(s0.elapsed().as_secs_f64() * 1e6);
            }
            pass_fresh[t] = summarize_samples_us(&mut samples, t0.elapsed().as_secs_f64());

            // 2e. MITM header-only (warm keep-alive)
            let mut sender =
                open_proxy_h1(proxy.local_addr(), ALLOWLIST_HOST, &hdr_proxy_auth, &hdr_tls_conn)
                    .await;
            let mut samples = Vec::with_capacity(REQUESTS_PER_TRIAL);
            let t0 = Instant::now();
            for _ in 0..REQUESTS_PER_TRIAL {
                let s0 = Instant::now();
                send_one_http_request(&mut sender, ALLOWLIST_HOST, &hdr_auth, Bytes::new()).await;
                samples.push(s0.elapsed().as_secs_f64() * 1e6);
            }
            mitm_hdr_warm[t] = summarize_samples_us(&mut samples, t0.elapsed().as_secs_f64());

            // 2f. MITM header-only (fresh CONNECT+TLS, warm leaf cert cache)
            let mut samples = Vec::with_capacity(REQUESTS_PER_TRIAL);
            let t0 = Instant::now();
            for _ in 0..REQUESTS_PER_TRIAL {
                let s0 = Instant::now();
                let mut s = open_proxy_h1(
                    proxy.local_addr(),
                    ALLOWLIST_HOST,
                    &hdr_proxy_auth,
                    &hdr_tls_conn,
                )
                .await;
                send_one_http_request(&mut s, ALLOWLIST_HOST, &hdr_auth, Bytes::new()).await;
                samples.push(s0.elapsed().as_secs_f64() * 1e6);
            }
            mitm_hdr_fresh_warm_leaf[t] =
                summarize_samples_us(&mut samples, t0.elapsed().as_secs_f64());

            // 2g. MITM header-only (fresh CONNECT+TLS, cold leaf cert mint per request)
            let cold_job = JobId::new(3, 100 + t as u64);
            let cold_reg = admin_client
                .register_sandbox(cold_job, 1, None, &sample_rules(false, COLD_WILDCARD))
                .expect("register cold-mint sandbox");
            let cold_ca_der = decode_pem_cert_der(&cold_reg.ca_cert_pem);
            let cold_tls_conn = TlsConnector::from(build_client_tls_config(&[&cold_ca_der]));
            let cold_proxy_auth = basic_auth_header(&cold_reg.proxy_token);
            let cold_ph = cold_reg
                .guest_env
                .iter()
                .find(|(k, _)| k == "OPENAI_API_KEY")
                .map(|(_, v)| v.clone())
                .expect("cold placeholder");
            let cold_auth = format!("Bearer {cold_ph}");

            let mut samples = Vec::with_capacity(REQUESTS_PER_TRIAL);
            let t0 = Instant::now();
            for i in 0..REQUESTS_PER_TRIAL {
                let host = format!("host-{i}.cold.example.com");
                let s0 = Instant::now();
                let mut s = open_proxy_h1(
                    proxy.local_addr(),
                    &host,
                    &cold_proxy_auth,
                    &cold_tls_conn,
                )
                .await;
                send_one_http_request(&mut s, &host, &cold_auth, Bytes::new()).await;
                samples.push(s0.elapsed().as_secs_f64() * 1e6);
            }
            mitm_hdr_cold_leaf[t] = summarize_samples_us(&mut samples, t0.elapsed().as_secs_f64());
            admin_client
                .unregister_sandbox(cold_job)
                .expect("unregister cold-mint sandbox");

            // 2h. MITM header + 4 KiB JSON body substitution (warm keep-alive)
            let mut sender = open_proxy_h1(
                proxy.local_addr(),
                ALLOWLIST_HOST,
                &body_proxy_auth,
                &body_tls_conn,
            )
            .await;
            let mut samples = Vec::with_capacity(REQUESTS_PER_TRIAL);
            let t0 = Instant::now();
            for _ in 0..REQUESTS_PER_TRIAL {
                let s0 = Instant::now();
                send_one_http_request(&mut sender, ALLOWLIST_HOST, &body_auth, body_4k.clone())
                    .await;
                samples.push(s0.elapsed().as_secs_f64() * 1e6);
            }
            mitm_body_warm[t] = summarize_samples_us(&mut samples, t0.elapsed().as_secs_f64());

            // 2i. MITM header + 4 KiB JSON body substitution (fresh CONNECT+TLS)
            let mut samples = Vec::with_capacity(REQUESTS_PER_TRIAL);
            let t0 = Instant::now();
            for _ in 0..REQUESTS_PER_TRIAL {
                let s0 = Instant::now();
                let mut s = open_proxy_h1(
                    proxy.local_addr(),
                    ALLOWLIST_HOST,
                    &body_proxy_auth,
                    &body_tls_conn,
                )
                .await;
                send_one_http_request(&mut s, ALLOWLIST_HOST, &body_auth, body_4k.clone()).await;
                samples.push(s0.elapsed().as_secs_f64() * 1e6);
            }
            mitm_body_fresh[t] = summarize_samples_us(&mut samples, t0.elapsed().as_secs_f64());
        }

        print_trial_summary("Direct TLS (warm keep-alive)", &direct_warm);
        print_trial_summary("Direct TLS (fresh TCP+TLS)", &direct_fresh);
        print_trial_summary("Switch blind passthrough (warm keep-alive)", &pass_warm);
        print_trial_summary("Switch blind passthrough (fresh CONNECT+TLS)", &pass_fresh);
        print_trial_summary("MITM header-only (warm keep-alive)", &mitm_hdr_warm);
        print_trial_summary("MITM header-only (fresh CONNECT, warm leaf)", &mitm_hdr_fresh_warm_leaf);
        print_trial_summary("MITM header-only (fresh CONNECT, cold leaf)", &mitm_hdr_cold_leaf);
        print_trial_summary("MITM header+4KiB body (warm keep-alive)", &mitm_body_warm);
        print_trial_summary("MITM header+4KiB body (fresh CONNECT+TLS)", &mitm_body_fresh);

        admin_client.unregister_sandbox(hdr_job).expect("unregister hdr");
        admin_client.unregister_sandbox(body_job).expect("unregister body");
        println!();

        // ====================================================================
        // Bench 3: 1,000-sandbox registration scale (10% egress_secrets mix)
        // ====================================================================
        println!("--- Bench 3: {SCALE_SANDBOXES}-sandbox registration scale ({TRIALS} trials, 10% egress_secrets adoption) ---");
        let mut scale_a_ms = [0.0f64; TRIALS];
        let mut scale_b_ms = [0.0f64; TRIALS];
        let mut scale_a_rss_delta_kib: Option<i64> = None;
        let mut scale_b_rss_delta_kib: Option<i64> = None;

        for t in 0..TRIALS {
            let rss_before_a = read_linux_vm_rss_kib();
            let t0 = Instant::now();
            for i in 0..SCALE_SANDBOXES {
                let job_id = JobId::new(4, (t * 100_000 + i + 1) as u64);
                let reg = admin_client
                    .register_sandbox(job_id, 1, None, &rules_opt)
                    .expect("scale A register");
                black_box(reg);
            }
            scale_a_ms[t] = t0.elapsed().as_secs_f64() * 1_000.0;
            if t == 0
                && let (Some(before), Some(after)) = (rss_before_a, read_linux_vm_rss_kib())
            {
                scale_a_rss_delta_kib = Some(after as i64 - before as i64);
            }
            assert_eq!(
                admin_client.stats().expect("scale A stats").registered_sandboxes,
                SCALE_SANDBOXES as u64
            );
            for i in 0..SCALE_SANDBOXES {
                let job_id = JobId::new(4, (t * 100_000 + i + 1) as u64);
                admin_client.unregister_sandbox(job_id).expect("scale A unregister");
            }

            // Option B: 100 egress_secrets registrations + 200 AEAD unseals + 700 no-ops.
            let rss_before_b = read_linux_vm_rss_kib();
            let t0 = Instant::now();
            for i in 0..SCALE_SANDBOXES {
                if i < SCALE_SANDBOXES / 10 {
                    let job_id = JobId::new(5, (t * 100_000 + i + 1) as u64);
                    let reg = admin_client
                        .register_sandbox(job_id, 1, None, &rules_opt)
                        .expect("scale B register");
                    black_box(reg);
                } else if i < (SCALE_SANDBOXES * 3) / 10 {
                    let pt = aead_open(&seal_key, &seal_nonce, seal_aad, &sealed_ct, &sealed_tag)
                        .expect("aead open");
                    let parsed = json::parse_slice(&pt, 64 * 1024).expect("parse env secrets");
                    black_box(parsed);
                }
            }
            scale_b_ms[t] = t0.elapsed().as_secs_f64() * 1_000.0;
            if t == 0
                && let (Some(before), Some(after)) = (rss_before_b, read_linux_vm_rss_kib())
            {
                scale_b_rss_delta_kib = Some(after as i64 - before as i64);
            }
            assert_eq!(
                admin_client.stats().expect("scale B stats").registered_sandboxes,
                (SCALE_SANDBOXES / 10) as u64
            );
            for i in 0..(SCALE_SANDBOXES / 10) {
                let job_id = JobId::new(5, (t * 100_000 + i + 1) as u64);
                admin_client.unregister_sandbox(job_id).expect("scale B unregister");
            }
        }

        let (a_med, a_min, a_max) = median_min_max(scale_a_ms);
        let (b_med, b_min, b_max) = median_min_max(scale_b_ms);
        println!(
            "  Option A (1000 CAs registered):              total={a_med:8.2} ms (min={a_min:6.2}, max={a_max:6.2})  rss_delta_kib={}",
            scale_a_rss_delta_kib
                .map(|v| v.to_string())
                .unwrap_or_else(|| "N/A".to_owned())
        );
        println!(
            "  Option B (100 CAs + 200 AEAD + 700 no-ops):  total={b_med:8.2} ms (min={b_min:6.2}, max={b_max:6.2})  rss_delta_kib={}",
            scale_b_rss_delta_kib
                .map(|v| v.to_string())
                .unwrap_or_else(|| "N/A".to_owned())
        );
        println!(
            "  1,000-sandbox registration speedup: {:.2}x (Option B vs Option A)",
            a_med / b_med.max(0.001)
        );

        admin.shutdown();
    });
}
