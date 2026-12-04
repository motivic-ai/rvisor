#![forbid(unsafe_code)]

//! End-to-end integration test for `EgressSecretProxyHook` wired to a live
//! `rvisor_worker_switch::EgressProxyServer` and a local mock upstream HTTP server.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_common::base64;
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker::hooks::{
    DEFAULT_GUEST_CA_BUNDLE_PATH, EgressSecretBinding, EgressSecretProxyHook, JobLifecycleHook,
};
use rvisor_worker_switch::egress_proxy::{
    AllowHostPattern, EgressProxyConfig, EgressProxyServer, PLACEHOLDER_PREFIX,
    SecretInjectionScope,
};

struct MockUpstreamServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockUpstreamServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock upstream");
        let addr = listener.local_addr().expect("mock upstream local_addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("mock-egress-upstream".to_owned())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(stream) = incoming else {
                        break;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                    handle_mock_http_connection(stream);
                }
            })
            .expect("spawn mock upstream thread");

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for MockUpstreamServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_mock_http_connection(stream: TcpStream) {
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }

    let mut auth = String::new();
    let mut proxy_auth = String::new();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((name, val)) = trimmed.split_once(':') {
                    if name.eq_ignore_ascii_case("authorization") {
                        auth = val.trim().to_owned();
                    } else if name.eq_ignore_ascii_case("proxy-authorization") {
                        proxy_auth = val.trim().to_owned();
                    }
                }
            }
        }
    }

    let body = format!("AUTH={auth}\nPROXY_AUTH={proxy_auth}\n");
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = writer.write_all(response.as_bytes());
    let _ = writer.flush();
}

/// Parse `http://<user>:<pass>@<host:port>` into `(basic_auth_header, proxy_addr)`.
fn parse_proxy_url(proxy_url: &str) -> (String, SocketAddr) {
    let without_scheme = proxy_url
        .strip_prefix("http://")
        .expect("proxy URL must start with http://");
    let (userinfo, addr_str) = without_scheme
        .split_once('@')
        .expect("proxy URL must contain userinfo@addr");
    let addr: SocketAddr = addr_str.parse().expect("valid proxy SocketAddr");
    let auth_header = format!("Basic {}", base64::encode_std(userinfo.as_bytes()));
    (auth_header, addr)
}

/// Send a plaintext HTTP/1.1 request through the proxy and return `(status_code, body)`.
fn send_http_via_proxy(
    proxy_addr: SocketAddr,
    proxy_auth_header: &str,
    target_host: &str,
    auth_header: &str,
) -> (u16, String) {
    let mut stream = TcpStream::connect(proxy_addr).expect("connect to egress proxy");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");

    let req = format!(
        "GET http://{target_host}/v1/models HTTP/1.1\r\n\
         Host: {target_host}\r\n\
         Proxy-Authorization: {proxy_auth_header}\r\n\
         Authorization: {auth_header}\r\n\
         Connection: close\r\n\
         \r\n"
    );
    stream
        .write_all(req.as_bytes())
        .expect("write HTTP proxy request");
    stream.flush().expect("flush HTTP proxy request");

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .expect("read HTTP proxy response");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .expect("valid HTTP/1.1 response with header terminator");
    let status_line = head.lines().next().expect("HTTP status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("HTTP status code token")
        .parse()
        .expect("numeric HTTP status code");
    (status, body.to_owned())
}

#[test]
fn egress_secret_proxy_hook_injects_secret_and_revokes_on_exit_committed() {
    let upstream = MockUpstreamServer::start();
    let target_host = "api.openai.test";

    let mut host_overrides = HashMap::new();
    host_overrides.insert(target_host.to_owned(), upstream.addr());

    let proxy_cfg = EgressProxyConfig {
        listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        worker_threads: 1,
        allow_private_upstreams: true,
        host_overrides,
        ..EgressProxyConfig::default()
    };
    let proxy = Arc::new(EgressProxyServer::start(proxy_cfg).expect("start EgressProxyServer"));
    let ca_tmp = tempfile::tempdir().expect("create CA stage tempdir");
    let hook = EgressSecretProxyHook::new(Arc::clone(&proxy), ca_tmp.path().join("ca-stage"));

    let job_id = JobId {
        shard: 1,
        sequence: 2896,
    };
    let tenant_id = 101;
    let attempt = 1;
    let epoch = PlacementEpoch(3);
    let real_secret = "sk-real-super-secret-value";

    let binding = EgressSecretBinding::proxy_injected(
        "OPENAI_API_KEY",
        real_secret,
        vec![AllowHostPattern::parse(target_host).expect("valid allow_host")],
        SecretInjectionScope::default(),
    );

    let prepared = hook
        .prepare_sandbox(job_id, tenant_id, attempt, epoch, &[binding])
        .expect("prepare_sandbox");

    // 1. Verify guest environment contains placeholder + proxy + CA vars, and NEVER real secret.
    assert!(prepared.proxy_registered);
    assert_eq!(hook.tracked_count(), 1);
    assert_eq!(proxy.stats().registered_sandboxes, 1);

    let env: HashMap<&str, &str> = prepared
        .guest_env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let placeholder = *env
        .get("OPENAI_API_KEY")
        .expect("OPENAI_API_KEY must be in guest_env");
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

    let http_proxy = *env.get("HTTP_PROXY").expect("HTTP_PROXY");
    assert_eq!(env.get("HTTPS_PROXY"), Some(&http_proxy));
    assert_eq!(env.get("http_proxy"), Some(&http_proxy));
    assert_eq!(env.get("https_proxy"), Some(&http_proxy));
    assert_eq!(
        env.get("SSL_CERT_FILE"),
        Some(&DEFAULT_GUEST_CA_BUNDLE_PATH)
    );
    assert_eq!(
        env.get("REQUESTS_CA_BUNDLE"),
        Some(&DEFAULT_GUEST_CA_BUNDLE_PATH)
    );
    assert_eq!(
        env.get("NODE_EXTRA_CA_CERTS"),
        Some(&DEFAULT_GUEST_CA_BUNDLE_PATH)
    );

    // 2. Verify staged CA PEM exists on disk and contains a valid PEM certificate.
    let ca_path = prepared
        .ca_pem_host_path
        .as_ref()
        .expect("staged CA PEM path must be present");
    assert!(ca_path.exists(), "staged CA PEM file must exist on disk");
    let ca_pem = fs::read_to_string(ca_path).expect("read staged CA PEM");
    assert!(
        ca_pem.contains("-----BEGIN CERTIFICATE-----")
            && ca_pem.contains("-----END CERTIFICATE-----"),
        "staged CA file must contain a PEM certificate"
    );

    // 3. Send a real HTTP request through the proxy with the guest's placeholder and proxy auth.
    let (proxy_auth_header, proxy_addr) = parse_proxy_url(http_proxy);
    let guest_auth = format!("Bearer {placeholder}");
    let (status, body) =
        send_http_via_proxy(proxy_addr, &proxy_auth_header, target_host, &guest_auth);
    assert_eq!(
        status, 200,
        "expected 200 from upstream via proxy, got: {body}"
    );
    assert!(
        body.contains(&format!("AUTH=Bearer {real_secret}\n")),
        "upstream must receive injected real secret, got: {body:?}"
    );
    assert!(
        body.contains("PROXY_AUTH=\n"),
        "Proxy-Authorization must be stripped before reaching upstream, got: {body:?}"
    );

    // 4. Tear down via JobLifecycleHook::on_exit_committed and verify fail-closed revocation.
    hook.on_exit_committed(job_id, attempt, epoch);
    assert!(
        !ca_path.exists(),
        "staged CA PEM file must be removed after on_exit_committed"
    );
    assert_eq!(hook.tracked_count(), 0);
    assert_eq!(proxy.stats().registered_sandboxes, 0);

    let (revoked_status, _) =
        send_http_via_proxy(proxy_addr, &proxy_auth_header, target_host, &guest_auth);
    assert_eq!(
        revoked_status, 407,
        "revoked sandbox proxy token must fail closed with 407 Proxy Authentication Required"
    );
}
