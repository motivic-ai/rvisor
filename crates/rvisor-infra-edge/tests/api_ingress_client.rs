#![forbid(unsafe_code)]

//! End-to-end loopback HTTP/1.1 integration tests for Issue #105:
//! `rvisor-infra-edge` <-> `rvisor-infra-api` ingress directory, ACME HTTP-01 lookup,
//! scale-from-zero replica wakeup, dedicated-pool async remote signer (RFC 8446 §4.4.3
//! + Hazard B:F4.3 per-tenant rate limiter), cert fetch, and private network aliases.
//!
//! Shared-machine isolation: every listener binds `127.0.0.1:0` only, and every background
//! server thread shuts down cleanly via RAII `Drop` guards.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_edge::api_client::{
    ApiClientConfig, ApiClientError, ApiDomainKind, ApiIngressDirectory, ApiIngressDirectoryConfig,
    ApiIngressTarget, ApiOwnershipState, ApiReplicaWakeup, ApiTlsMode, AsyncRemoteSignerConfig,
    AsyncRemoteSignerPool, DirectoryVersionWatcher, HttpCertFetchClient, HttpRemoteSignBackend,
    MAX_WAKE_DEMAND_TTL, RemoteSignBackend, RemoteSignScheme, SignPoolError, SignRequest,
    base64_decode, base64_encode, build_tls13_server_cert_verify_payload,
};
use rvisor_infra_edge::proxy_tier::{
    AcmeChallengeLookup, AcmeHttp01Server, BalancingPolicy, ExposureMode, HashKeySource, HoldStats,
    IngressDirectory, IngressResolveError, ProxyTierConfig, ProxyTierServer, ReplicaState,
    ReplicaWakeup, RequestContext, ScaleFromZeroConfig, ScaleFromZeroCoordinator,
    ScaleFromZeroError, TLS_ALERT_FATAL_INTERNAL_ERROR, WakeDemand,
};
use rvisor_infra_edge::sni_proxy::{ProxyV2Header, build_tls_client_hello};
use rvisor_protocol::JobId;

// ===========================================================================
// Reusable RAII Mock `rvisor-infra-api` HTTP/1.1 Server (`127.0.0.1:0`)
// ===========================================================================

#[derive(Clone, Debug)]
struct MockHttpRequest {
    method: String,
    path: String,
    query: Option<String>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl MockHttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn query_param(&self, key: &str) -> Option<String> {
        let q = self.query.as_deref()?;
        for pair in q.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            if k == key {
                return Some(percent_decode(v));
            }
        }
        None
    }
}

#[derive(Clone, Debug)]
struct MockHttpResponse {
    status: u16,
    reason: &'static str,
    body: Vec<u8>,
    chunked: bool,
    extra_headers: Vec<(String, String)>,
}

impl MockHttpResponse {
    fn json(status: u16, reason: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            body: body.into().into_bytes(),
            chunked: false,
            extra_headers: Vec::new(),
        }
    }

    fn json_chunked(status: u16, reason: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            body: body.into().into_bytes(),
            chunked: true,
            extra_headers: Vec::new(),
        }
    }

    fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }
}

type MockHandler = Arc<dyn Fn(MockHttpRequest) -> MockHttpResponse + Send + Sync>;

struct MockApiServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    conn_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl MockApiServer {
    fn start(handler: MockHandler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock api server");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let conn_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let conn_threads_bg = Arc::clone(&conn_threads);

        let accept_thread = thread::Builder::new()
            .name("test-mock-api-accept".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let h = Arc::clone(&handler);
                            if let Ok(jh) = thread::Builder::new()
                                .name("test-mock-api-conn".into())
                                .spawn(move || serve_mock_http_conn(stream, h.as_ref()))
                            {
                                let mut conns = conn_threads_bg.lock().unwrap();
                                conns.retain(|t| !t.is_finished());
                                conns.push(jh);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => break,
                    }
                }
            })
            .expect("spawn mock api accept thread");

        Self {
            addr,
            stop,
            accept_thread: Some(accept_thread),
            conn_threads,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for MockApiServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        let handles: Vec<JoinHandle<()>> = std::mem::take(&mut *self.conn_threads.lock().unwrap());
        for h in handles {
            let _ = h.join();
        }
    }
}

fn serve_mock_http_conn(
    mut stream: TcpStream,
    handler: &(dyn Fn(MockHttpRequest) -> MockHttpResponse + Send + Sync),
) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(_) => return,
        }
    };

    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = header_text.split("\r\n");
    let Some(req_line) = lines.next() else {
        return;
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("");
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), Some(q.to_owned())),
        None => (target.to_owned(), None),
    };

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_owned();
            let val = v.trim().to_owned();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse().unwrap_or(0);
            }
            headers.push((key, val));
        }
    }

    let mut body = raw[header_end + 4..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(_) => return,
        }
    }
    body.truncate(content_length);

    let resp = handler(MockHttpRequest {
        method,
        path,
        query,
        headers,
        body,
    });

    let mut extra = String::new();
    for (k, v) in &resp.extra_headers {
        extra.push_str(k);
        extra.push_str(": ");
        extra.push_str(v);
        extra.push_str("\r\n");
    }

    if resp.chunked {
        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\n{}Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            resp.status, resp.reason, extra
        );
        let _ = stream.write_all(head.as_bytes());
        // Split response across two chunks to exercise multi-chunk decoding.
        let mid = resp.body.len() / 2;
        for part in [&resp.body[..mid], &resp.body[mid..]] {
            if !part.is_empty() {
                let _ = write!(stream, "{:x}\r\n", part.len());
                let _ = stream.write_all(part);
                let _ = stream.write_all(b"\r\n");
            }
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    } else {
        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n",
            resp.status,
            resp.reason,
            extra,
            resp.body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&resp.body);
    }
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Lightweight RAII mock PROXY v2 backend replica for scale-from-zero ClientHello replay tests.
struct MockProxyV2Backend {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    hits: Arc<AtomicUsize>,
    authorities: Arc<Mutex<Vec<Option<String>>>>,
    thread: Option<JoinHandle<()>>,
}

impl MockProxyV2Backend {
    fn start(tag: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock backend");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let hits = Arc::new(AtomicUsize::new(0));
        let authorities = Arc::new(Mutex::new(Vec::new()));

        let stop_bg = Arc::clone(&stop);
        let hits_bg = Arc::clone(&hits);
        let auth_bg = Arc::clone(&authorities);

        let thread = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let hits_c = Arc::clone(&hits_bg);
                        let auth_c = Arc::clone(&auth_bg);
                        thread::spawn(move || {
                            let Ok(hdr) = ProxyV2Header::read_from(&mut stream) else {
                                return;
                            };
                            let mut payload = [0u8; 4096];
                            let Ok(n) = stream.read(&mut payload) else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            hits_c.fetch_add(1, Ordering::AcqRel);
                            auth_c
                                .lock()
                                .unwrap()
                                .push(hdr.authority().map(str::to_owned));
                            let _ = stream.write_all(tag.as_bytes());
                            let _ = stream.flush();
                            let _ = stream.shutdown(Shutdown::Both);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            hits,
            authorities,
            thread: Some(thread),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::Acquire)
    }
}

impl Drop for MockProxyV2Backend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn send_sni_and_read_reply(proxy_addr: SocketAddr, sni: &str) -> Vec<u8> {
    send_sni_and_read_reply_timeout(proxy_addr, sni, Duration::from_secs(10))
}

fn send_sni_and_read_reply_timeout(
    proxy_addr: SocketAddr,
    sni: &str,
    read_timeout: Duration,
) -> Vec<u8> {
    let mut client = TcpStream::connect(proxy_addr).expect("connect proxy");
    let _ = client.set_nodelay(true);
    let _ = client.set_read_timeout(Some(read_timeout));
    let hello = build_tls_client_hello(sni, 1800, 0);
    client.write_all(&hello).expect("write ClientHello");
    let mut reply = Vec::new();
    let _ = client.read_to_end(&mut reply);
    reply
}

fn wait_for(timeout: Duration, what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Deterministic mock version-waiter state matching `GET /v1/internal/ingress/version`.
struct MockVersionHub {
    state: Mutex<(u64, bool)>,
    cv: Condvar,
    calls: AtomicUsize,
    active: AtomicUsize,
    max_concurrent: AtomicUsize,
}

impl MockVersionHub {
    fn new(initial_version: u64) -> Self {
        Self {
            state: Mutex::new((initial_version, false)),
            cv: Condvar::new(),
            calls: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            max_concurrent: AtomicUsize::new(0),
        }
    }

    fn version(&self) -> u64 {
        self.state.lock().unwrap().0
    }

    fn set_version(&self, new_version: u64) {
        let mut st = self.state.lock().unwrap();
        if new_version > st.0 {
            st.0 = new_version;
        }
        self.cv.notify_all();
    }

    fn shutdown(&self) {
        let mut st = self.state.lock().unwrap();
        st.1 = true;
        self.cv.notify_all();
    }

    fn wait_after(&self, after: u64, timeout: Duration) -> u64 {
        struct ActiveGuard<'a>(&'a AtomicUsize);
        impl Drop for ActiveGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }

        self.calls.fetch_add(1, Ordering::AcqRel);
        let cur = self.active.fetch_add(1, Ordering::AcqRel) + 1;
        self.max_concurrent.fetch_max(cur, Ordering::AcqRel);
        let _guard = ActiveGuard(&self.active);

        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        while !st.1 && st.0 <= after {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (guard, _) = self.cv.wait_timeout(st, rem).unwrap();
            st = guard;
        }
        st.0
    }
}

struct ShutdownHubOnDrop(Arc<MockVersionHub>);

impl Drop for ShutdownHubOnDrop {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

fn replica_pool_lookup_json(
    hostname: &str,
    service_id: &str,
    version: u64,
    backend_addr: Option<SocketAddr>,
) -> String {
    let replicas = match backend_addr {
        Some(addr) => format!(
            r#"{{ "job_id": "1:10", "endpoint": "{addr}", "state": "healthy", "reported_load_score": 10 }}"#
        ),
        None => String::new(),
    };
    format!(
        r#"{{
            "routable": true,
            "hostname": "{hostname}",
            "directory_version": {version},
            "tenant_id": 100,
            "domain_kind": "platform_wildcard",
            "exposure_mode": "shared_proxy",
            "cert_id": 1,
            "cert_tenant_id": 0,
            "ownership_state": "platform_wildcard",
            "target": {{
                "kind": "replica_pool",
                "service_id": "{service_id}",
                "tenant_id": 100,
                "network_id": 100,
                "balancing_policy": {{ "kind": "least_in_flight" }},
                "scale_from_zero": true,
                "drain_timeout_ms": 5000,
                "replicas": [{replicas}]
            }}
        }}"#
    )
}

// ===========================================================================
// Test 1: ApiIngressDirectory Cache, directory_version Invalidation & Fail-Closed 4xx
// ===========================================================================

#[test]
fn api_ingress_directory_caching_version_invalidation_and_fail_closed_errors() {
    let lookup_calls = Arc::new(AtomicUsize::new(0));
    let version = Arc::new(AtomicUsize::new(42));
    let calls_bg = Arc::clone(&lookup_calls);
    let ver_bg = Arc::clone(&version);

    let server = MockApiServer::start(Arc::new(move |req| {
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/v1/ingress/lookup");
        assert_eq!(req.header("authorization"), Some("Bearer edge-dir-token"));
        calls_bg.fetch_add(1, Ordering::AcqRel);
        let ver = ver_bg.load(Ordering::Acquire);
        let host = req.query_param("host").unwrap_or_default();

        match host.as_str() {
            "foo.apps.rvisor.local" => {
                let body = format!(
                    r#"{{
                        "routable": true,
                        "hostname": "foo.apps.rvisor.local",
                        "directory_version": {ver},
                        "tenant_id": 100,
                        "domain_kind": "platform_wildcard",
                        "exposure_mode": "shared_proxy",
                        "cert_id": 1,
                        "cert_tenant_id": 0,
                        "ownership_state": "platform_wildcard",
                        "target": {{
                            "kind": "single_job",
                            "job_id": "1:42",
                            "network_id": 100,
                            "port": 8080,
                            "tls_mode": "terminate"
                        }}
                    }}"#
                );
                // Exercise chunked transfer decoding on version 43!
                if ver >= 43 {
                    MockHttpResponse::json_chunked(200, "OK", body)
                } else {
                    MockHttpResponse::json(200, "OK", body)
                }
            }
            "passthrough.apps.rvisor.local" => MockHttpResponse::json(
                200,
                "OK",
                format!(
                    r#"{{
                        "routable": true,
                        "hostname": "passthrough.apps.rvisor.local",
                        "directory_version": {ver},
                        "tenant_id": 101,
                        "domain_kind": "platform_wildcard",
                        "exposure_mode": "public_ipv6",
                        "cert_id": null,
                        "cert_tenant_id": null,
                        "ownership_state": "platform_wildcard",
                        "target": {{
                            "kind": "single_job",
                            "job_id": "2:99",
                            "network_id": 101,
                            "port": 443,
                            "tls_mode": "passthrough",
                            "endpoint": "127.0.0.1:19443"
                        }}
                    }}"#
                ),
            ),
            "api.rvisor.local" => MockHttpResponse::json(
                403,
                "Forbidden",
                format!(r#"{{"error":"reserved_domain","directory_version":{ver}}}"#),
            ),
            "pending.example.com" => MockHttpResponse::json(
                403,
                "Forbidden",
                format!(r#"{{"error":"domain_not_verified","directory_version":{ver}}}"#),
            ),
            "revoked.example.com" => MockHttpResponse::json(
                403,
                "Forbidden",
                format!(r#"{{"error":"domain_revoked","directory_version":{ver}}}"#),
            ),
            "bad..host" => MockHttpResponse::json(
                400,
                "Bad Request",
                format!(r#"{{"error":"invalid_hostname","directory_version":{ver}}}"#),
            ),
            _ => MockHttpResponse::json(
                404,
                "Not Found",
                format!(r#"{{"error":"not_found","directory_version":{ver}}}"#),
            ),
        }
    }));

    let cfg = ApiIngressDirectoryConfig::new(
        ApiClientConfig::new(server.addr()).with_bearer_token("edge-dir-token"),
    )
    .with_ttls(Duration::from_secs(5), Duration::from_millis(80));
    let dir = ApiIngressDirectory::new(cfg);

    // 1a. Positive cache miss -> hit (case + trailing dot normalized to same key).
    let r1 = dir
        .resolve_hostname("foo.apps.rvisor.local")
        .expect("single_job resolves");
    assert_eq!(r1.service_id, "job:1:42");
    assert_eq!(r1.tenant_id, 100);
    assert_eq!(r1.network_id, 100);
    assert_eq!(r1.exposure, ExposureMode::SharedProxy);
    assert!(!r1.is_custom_domain);
    assert_eq!(dir.directory_version(), 42);
    assert_eq!(lookup_calls.load(Ordering::Acquire), 1);

    let r2 = dir
        .resolve_hostname("FOO.APPS.RVISOR.LOCAL.")
        .expect("normalized cache hit");
    assert_eq!(r2.service_id, "job:1:42");
    assert_eq!(
        lookup_calls.load(Ordering::Acquire),
        1,
        "positive TTL cache hit must not issue another HTTP call"
    );

    // Inspect cached raw single_job metadata (port, tls_mode, cert_id, etc.).
    let cached = dir
        .cached_lookup("foo.apps.rvisor.local")
        .expect("raw lookup cached");
    assert_eq!(cached.directory_version, 42);
    assert_eq!(cached.domain_kind, ApiDomainKind::PlatformWildcard);
    assert_eq!(cached.ownership_state, ApiOwnershipState::PlatformWildcard);
    assert_eq!(cached.cert_id, Some(1));
    assert_eq!(cached.cert_tenant_id, Some(0));
    match cached.target {
        ApiIngressTarget::SingleJob(sj) => {
            assert_eq!(sj.job_id, JobId::new(1, 42));
            assert_eq!(sj.port, 8080);
            assert_eq!(sj.tls_mode, ApiTlsMode::Terminate);
        }
        other => panic!("expected SingleJob target, got {other:?}"),
    }

    // 1b. Version bump + explicit invalidation refreshes cleanly (via chunked encoding).
    version.store(43, Ordering::Release);
    dir.invalidate_if_stale(43);
    let _ = dir
        .resolve_hostname("foo.apps.rvisor.local")
        .expect("refresh after invalidate_if_stale");
    assert_eq!(dir.directory_version(), 43);
    assert_eq!(lookup_calls.load(Ordering::Acquire), 2);

    // Explicit invalidate_hostname also triggers refresh.
    version.store(44, Ordering::Release);
    dir.invalidate_hostname("FOO.apps.rvisor.local.");
    let _ = dir
        .resolve_hostname("foo.apps.rvisor.local")
        .expect("refresh after invalidate_hostname");
    assert_eq!(dir.directory_version(), 44);
    assert_eq!(lookup_calls.load(Ordering::Acquire), 3);

    // 1c. Fail-closed 403 (`reserved_domain`, `domain_not_verified`, `domain_revoked`) + 404 + 400.
    assert_eq!(
        dir.resolve_hostname("api.rvisor.local").err(),
        Some(IngressResolveError::ReservedPlatformDomain)
    );
    assert_eq!(
        dir.resolve_hostname("pending.example.com").err(),
        Some(IngressResolveError::CustomDomainUnverified)
    );
    assert_eq!(
        dir.resolve_hostname("revoked.example.com").err(),
        Some(IngressResolveError::CustomDomainRevoked)
    );
    assert_eq!(
        dir.resolve_hostname("unknown.apps.rvisor.local").err(),
        Some(IngressResolveError::NotFound)
    );
    let calls_after_4xx = lookup_calls.load(Ordering::Acquire);
    assert_eq!(calls_after_4xx, 7);

    // Negative TTL cache prevents repeated HTTP hits for all 403/404 hostnames.
    assert_eq!(
        dir.resolve_hostname("api.rvisor.local").err(),
        Some(IngressResolveError::ReservedPlatformDomain)
    );
    assert_eq!(
        dir.resolve_hostname("pending.example.com").err(),
        Some(IngressResolveError::CustomDomainUnverified)
    );
    assert_eq!(
        dir.resolve_hostname("revoked.example.com").err(),
        Some(IngressResolveError::CustomDomainRevoked)
    );
    assert_eq!(
        dir.resolve_hostname("unknown.apps.rvisor.local").err(),
        Some(IngressResolveError::NotFound)
    );
    assert_eq!(
        lookup_calls.load(Ordering::Acquire),
        calls_after_4xx,
        "negative TTL cache must absorb repeated 403/404 lookups"
    );

    // After negative_ttl expires, re-queries the API.
    thread::sleep(Duration::from_millis(100));
    assert_eq!(
        dir.resolve_hostname("unknown.apps.rvisor.local").err(),
        Some(IngressResolveError::NotFound)
    );
    assert_eq!(lookup_calls.load(Ordering::Acquire), calls_after_4xx + 1);

    // Direct lookup_raw exposes exact 400 `invalid_hostname` and `directory_version`.
    let bad_err = dir
        .lookup_raw("bad..host")
        .expect_err("400 invalid_hostname");
    assert_eq!(
        bad_err,
        ApiClientError::ApiError {
            status: 400,
            code: "invalid_hostname".into(),
            directory_version: Some(44),
        }
    );

    // Also verify single_job with passthrough + optional endpoint + public_ipv6 exposure.
    let pt_resolved = dir
        .resolve_hostname("passthrough.apps.rvisor.local")
        .expect("passthrough single_job resolves");
    assert_eq!(pt_resolved.service_id, "job:2:99");
    assert_eq!(pt_resolved.exposure, ExposureMode::PublicIpv6);
    assert_eq!(pt_resolved.pool.eligible_replica_count(), 1);
    let pt_raw = dir
        .cached_lookup("passthrough.apps.rvisor.local")
        .expect("passthrough raw cached");
    assert_eq!(pt_raw.cert_id, None);
    match pt_raw.target {
        ApiIngressTarget::SingleJob(sj) => {
            assert_eq!(sj.tls_mode, ApiTlsMode::Passthrough);
            assert_eq!(sj.port, 443);
            assert_eq!(sj.endpoint, Some("127.0.0.1:19443".parse().unwrap()));
        }
        other => panic!("expected SingleJob, got {other:?}"),
    }

    // invalidate_all clears every cached entry.
    assert!(dir.cache_len() > 0);
    dir.invalidate_all();
    assert_eq!(dir.cache_len(), 0);
}

// ===========================================================================
// Test 2: Live ReplicaPool Reconciliation Preserving Active InFlightLease
// ===========================================================================

#[test]
fn api_ingress_directory_reconciles_live_replica_pool_preserving_in_flight_leases() {
    let phase = Arc::new(AtomicUsize::new(1));
    let phase_bg = Arc::clone(&phase);

    let server = MockApiServer::start(Arc::new(move |req| {
        assert_eq!(req.path, "/v1/ingress/lookup");
        let p = phase_bg.load(Ordering::Acquire);
        let body = match p {
            1 => {
                r#"{
                "routable": true,
                "hostname": "pool.example.com",
                "directory_version": 10,
                "tenant_id": 100,
                "domain_kind": "custom",
                "exposure_mode": "dedicated_url",
                "cert_id": 9,
                "cert_tenant_id": 100,
                "ownership_state": "verified",
                "target": {
                    "kind": "replica_pool",
                    "service_id": "svc-a",
                    "tenant_id": 100,
                    "network_id": 200,
                    "balancing_policy": { "kind": "least_loaded_reported" },
                    "scale_from_zero": false,
                    "drain_timeout_ms": 5000,
                    "replicas": [
                        { "job_id": "1:10", "endpoint": "127.0.0.1:18010", "state": "healthy", "reported_load_score": 100 },
                        { "job_id": "1:11", "endpoint": "127.0.0.1:18011", "state": "healthy", "reported_load_score": 500 }
                    ]
                }
            }"#
            }
            2 => {
                r#"{
                "routable": true,
                "hostname": "pool.example.com",
                "directory_version": 11,
                "tenant_id": 100,
                "domain_kind": "custom",
                "exposure_mode": "dedicated_url",
                "cert_id": 9,
                "cert_tenant_id": 100,
                "ownership_state": "verified",
                "target": {
                    "kind": "replica_pool",
                    "service_id": "svc-a",
                    "tenant_id": 100,
                    "network_id": 200,
                    "balancing_policy": { "kind": "least_loaded_reported" },
                    "scale_from_zero": false,
                    "drain_timeout_ms": 5000,
                    "replicas": [
                        { "job_id": "1:10", "endpoint": "127.0.0.1:18010", "state": "draining", "reported_load_score": 9000 },
                        { "job_id": "1:12", "endpoint": "127.0.0.1:18012", "state": "healthy", "reported_load_score": 250 },
                        { "job_id": "1:13", "endpoint": "127.0.0.1:18013", "state": "unhealthy", "reported_load_score": 10 }
                    ]
                }
            }"#
            }
            _ => {
                r#"{
                "routable": true,
                "hostname": "pool.example.com",
                "directory_version": 12,
                "tenant_id": 100,
                "domain_kind": "custom",
                "exposure_mode": "dedicated_url",
                "cert_id": 9,
                "cert_tenant_id": 100,
                "ownership_state": "verified",
                "target": {
                    "kind": "replica_pool",
                    "service_id": "svc-a",
                    "tenant_id": 100,
                    "network_id": 200,
                    "balancing_policy": { "kind": "bounded_consistent_hash", "key": "header", "load_bound": 125 },
                    "scale_from_zero": true,
                    "drain_timeout_ms": 5000,
                    "replicas": [
                        { "job_id": "1:12", "endpoint": "127.0.0.1:18012", "state": "healthy", "reported_load_score": 1200 },
                        { "job_id": "1:14", "endpoint": "127.0.0.1:18014", "state": "healthy", "reported_load_score": 50 }
                    ]
                }
            }"#
            }
        };
        MockHttpResponse::json(200, "OK", body)
    }));

    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        server.addr(),
    )));

    // Phase 1: 1:10 (load 100) and 1:11 (load 500) healthy.
    let res1 = dir
        .resolve_hostname("pool.example.com")
        .expect("phase 1 resolve");
    assert!(res1.is_custom_domain);
    assert_eq!(res1.exposure, ExposureMode::DedicatedUrl);
    assert_eq!(res1.pool.eligible_replica_count(), 2);

    // Acquire an active InFlightLease on the lowest-loaded replica (1:10).
    let ctx = RequestContext::from_client_addr("198.51.100.7:44321".parse().unwrap());
    let lease_r10 = res1
        .pool
        .acquire_replica(&ctx)
        .expect("acquire least loaded replica");
    assert_eq!(lease_r10.replica_id(), JobId::new(1, 10));
    assert_eq!(lease_r10.current_in_flight(), 1);

    // Phase 2: 1:10 -> draining (load 9000), 1:11 -> removed, 1:12 -> added healthy (250),
    //          1:13 -> added unhealthy (10).
    phase.store(2, Ordering::Release);
    dir.invalidate_hostname("pool.example.com");
    let res2 = dir
        .resolve_hostname("pool.example.com")
        .expect("phase 2 resolve");
    assert!(
        Arc::ptr_eq(&res1.pool, &res2.pool),
        "cache refresh must reconcile the exact same live Arc<ServicePool> in place"
    );
    assert_eq!(dir.directory_version(), 11);

    // Verify 1:10 is Draining while preserving its active InFlightLease counter == 1!
    let snap = res2.pool.replica_snapshot();
    assert_eq!(snap.len(), 3, "1:10 draining, 1:12 healthy, 1:13 unhealthy");
    let r10_entry = snap
        .iter()
        .find(|(id, _, _)| *id == JobId::new(1, 10))
        .expect("1:10 still present while draining");
    assert_eq!(r10_entry.1, 1, "active InFlightLease counter preserved!");
    assert!(matches!(r10_entry.2, ReplicaState::Draining { .. }));
    assert!(
        !snap.iter().any(|(id, _, _)| *id == JobId::new(1, 11)),
        "disappeared replica 1:11 must be removed"
    );
    assert_eq!(
        res2.pool
            .replica_reported_load(JobId::new(1, 10))
            .map(|(s, _)| s),
        Some(9000)
    );
    assert_eq!(
        res2.pool
            .replica_reported_load(JobId::new(1, 12))
            .map(|(s, _)| s),
        Some(250)
    );
    assert_eq!(
        res2.pool.eligible_replica_count(),
        1,
        "only 1:12 is eligible (1:10 draining, 1:13 unhealthy)"
    );

    // New traffic MUST route exclusively to 1:12 (never draining 1:10 or unhealthy 1:13).
    for _ in 0..8 {
        let l = res2.pool.acquire_replica(&ctx).expect("acquire 1:12");
        assert_eq!(l.replica_id(), JobId::new(1, 12));
    }

    // Dropping the old lease on draining 1:10 cleanly decrements its preserved counter to 0.
    assert_eq!(lease_r10.current_in_flight(), 1);
    drop(lease_r10);
    let snap_after_drop = res2.pool.replica_snapshot();
    let r10_after = snap_after_drop
        .iter()
        .find(|(id, _, _)| *id == JobId::new(1, 10))
        .unwrap();
    assert_eq!(r10_after.1, 0);

    // Phase 3: policy changes to BoundedConsistentHash(Header, 125), scale_from_zero=true,
    //          1:10 & 1:13 removed, 1:14 added healthy.
    phase.store(3, Ordering::Release);
    dir.invalidate_hostname("pool.example.com");
    let res3 = dir
        .resolve_hostname("pool.example.com")
        .expect("phase 3 resolve");
    assert!(Arc::ptr_eq(&res1.pool, &res3.pool));
    assert_eq!(dir.directory_version(), 12);
    assert!(res3.pool.scale_from_zero());
    assert_eq!(
        res3.pool.policy(),
        BalancingPolicy::BoundedConsistentHash {
            key_source: HashKeySource::Header("x-routing-key".into()),
            load_bound_pct: 125,
        }
    );
    assert_eq!(res3.pool.eligible_replica_count(), 2);
    assert_eq!(
        res3.pool
            .replica_reported_load(JobId::new(1, 12))
            .map(|(s, _)| s),
        Some(1200)
    );
    assert_eq!(
        res3.pool
            .replica_reported_load(JobId::new(1, 14))
            .map(|(s, _)| s),
        Some(50)
    );
}

// ===========================================================================
// Test 3: End-to-End ScaleFromZeroCoordinator + ApiIngressDirectory + ApiReplicaWakeup
//         (non-blocking POST wake + GET /v1/internal/ingress/version long-poll)
// ===========================================================================

#[test]
fn end_to_end_scale_from_zero_holds_client_hello_wakes_via_api_and_replays() {
    let backend = MockProxyV2Backend::start("API_WOKEN_OK");
    let backend_addr = backend.addr;

    let woken = Arc::new(AtomicBool::new(false));
    let hub = Arc::new(MockVersionHub::new(20));
    let wakeup_calls = Arc::new(AtomicUsize::new(0));
    let wakeup_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let lookup_calls = Arc::new(AtomicUsize::new(0));

    let woken_bg = Arc::clone(&woken);
    let hub_bg = Arc::clone(&hub);
    let wake_calls_bg = Arc::clone(&wakeup_calls);
    let wake_bodies_bg = Arc::clone(&wakeup_bodies);
    let lookup_calls_bg = Arc::clone(&lookup_calls);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                lookup_calls_bg.fetch_add(1, Ordering::AcqRel);
                let host = req.query_param("host").unwrap_or_default();
                let ver = hub_bg.version();
                if host == "cold.apps.rvisor.local" {
                    let ep = woken_bg.load(Ordering::Acquire).then_some(backend_addr);
                    MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json("cold.apps.rvisor.local", "svc-cold", ver, ep),
                    )
                } else {
                    MockHttpResponse::json(
                        404,
                        "Not Found",
                        format!(r#"{{"error":"not_found","directory_version":{ver}}}"#),
                    )
                }
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                assert_eq!(
                    req.header("authorization"),
                    Some("Bearer internal-wake-tok")
                );
                let body_str = String::from_utf8_lossy(&req.body);
                assert!(body_str.contains("svc-cold"));
                assert!(
                    body_str.contains("\"wait\":false"),
                    "wakeup body must set wait=false: {body_str}"
                );
                assert!(
                    body_str.contains("\"queued\":"),
                    "wakeup body must carry queued count: {body_str}"
                );
                assert!(
                    body_str.contains("\"timeout_ms\":"),
                    "wakeup body must carry timeout_ms: {body_str}"
                );
                wake_bodies_bg.lock().unwrap().push(body_str.into_owned());
                wake_calls_bg.fetch_add(1, Ordering::AcqRel);
                let ver = hub_bg.version();
                MockHttpResponse::json(202, "Accepted", format!(r#"{{"directory_version":{ver}}}"#))
            }
            ("GET", "/v1/internal/ingress/version") => {
                assert_eq!(
                    req.header("authorization"),
                    Some("Bearer internal-wake-tok")
                );
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let timeout_ms: u64 = req
                    .query_param("timeout_ms")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(5_000);
                let ver = hub_bg.wait_after(after, Duration::from_millis(timeout_ms));
                MockHttpResponse::json(200, "OK", format!(r#"{{"directory_version":{ver}}}"#))
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _hub_guard = ShutdownHubOnDrop(Arc::clone(&hub));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("internal-wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            max_held_connections_per_service: 16,
            max_held_connections_global: 64,
            max_held_bytes_global: 1024 * 1024,
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start proxy tier server");
    let proxy_addr = proxy.local_addr();

    // 4 concurrent TLS ClientHellos arrive at cold service -> held -> non-blocking POST wake
    // -> watcher parks on GET /v1/internal/ingress/version -> replica becomes ready and version
    // rises -> watcher refreshes pool -> all 4 replay seamlessly.
    let handles: Vec<_> = (0..4)
        .map(|_| {
            thread::spawn(move || send_sni_and_read_reply(proxy_addr, "cold.apps.rvisor.local"))
        })
        .collect();

    wait_for(
        Duration::from_secs(5),
        "all 4 cold clients held and version long-poll parked",
        || {
            coord.hold_stats().global_held_conns == 4
                && wakeup_calls.load(Ordering::Acquire) >= 1
                && hub.active.load(Ordering::Acquire) == 1
        },
    );

    woken.store(true, Ordering::Release);
    hub.set_version(21);

    for h in handles {
        let reply = h.join().unwrap();
        assert_eq!(reply, b"API_WOKEN_OK");
    }

    assert_eq!(backend.hits(), 4);
    let calls = wakeup_calls.load(Ordering::Acquire);
    assert!(
        (1..=3).contains(&calls),
        "4 concurrent cold clients must trigger doubling wakeup POSTs (1..=3), got {calls}"
    );
    {
        let bodies = wakeup_bodies.lock().unwrap();
        assert_eq!(bodies.len(), calls);
        assert!(
            bodies.iter().any(|b| b.contains("\"queued\":1")),
            "initial wakeup POST must report queued=1, got {bodies:?}"
        );
        assert!(
            bodies.iter().all(|b| b.contains("\"wait\":false")),
            "every wakeup POST must pass wait=false, got {bodies:?}"
        );
    }
    assert_eq!(
        dir.directory_version(),
        21,
        "directory must have refreshed to post-wakeup directory_version 21"
    );
    assert!(
        lookup_calls.load(Ordering::Acquire) >= 2,
        "directory must have been invalidated & refreshed after version bump"
    );
    assert_eq!(coord.hold_stats(), HoldStats::default());
    let auths = backend.authorities.lock().unwrap();
    assert_eq!(auths.len(), 4);
    assert!(
        auths
            .iter()
            .all(|a| a.as_deref() == Some("cold.apps.rvisor.local"))
    );
    drop(auths);

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}

// ===========================================================================
// Test 4: End-to-End AcmeHttp01Server Backed Live by ApiIngressDirectory
// ===========================================================================

#[test]
fn acme_http01_server_backed_live_by_api_ingress_directory() {
    let api_hits = Arc::new(AtomicUsize::new(0));
    let api_hits_bg = Arc::clone(&api_hits);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        assert_eq!(req.method, "GET");
        api_hits_bg.fetch_add(1, Ordering::AcqRel);
        if req.path == "/v1/ingress/acme/app.custom.example/tok_live_98765" {
            MockHttpResponse::json(
                200,
                "OK",
                r#"{
                    "hostname": "app.custom.example",
                    "token": "tok_live_98765",
                    "key_authorization": "tok_live_98765.thumbprint_abc123",
                    "directory_version": 77
                }"#,
            )
        } else {
            MockHttpResponse::json(
                404,
                "Not Found",
                r#"{"error":"not_found","directory_version":77}"#,
            )
        }
    }));

    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        ApiClientConfig::new(api_server.addr()),
    )));

    let mut acme_srv = AcmeHttp01Server::start_with_lookup(
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&dir) as Arc<dyn AcmeChallengeLookup>,
    )
    .expect("start acme http-01 server");
    let acme_addr = acme_srv.local_addr();

    let send_acme = |host_header: &str, path: &str| -> String {
        let mut s = TcpStream::connect(acme_addr).expect("connect acme server");
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let req =
            format!("GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    };

    // Valid challenge with uppercase Host + explicit :80 port -> normalized & served 200 OK.
    let ok = send_acme(
        "APP.CUSTOM.EXAMPLE:80",
        "/.well-known/acme-challenge/tok_live_98765",
    );
    assert!(ok.starts_with("HTTP/1.1 200 OK\r\n"), "got: {ok}");
    assert!(
        ok.ends_with("\r\n\r\ntok_live_98765.thumbprint_abc123"),
        "got: {ok}"
    );
    assert_eq!(dir.directory_version(), 77);
    assert_eq!(api_hits.load(Ordering::Acquire), 1);

    // Unknown token -> 404 Not Found.
    let miss = send_acme(
        "app.custom.example",
        "/.well-known/acme-challenge/unknown_token",
    );
    assert!(
        miss.starts_with("HTTP/1.1 404 Not Found\r\n"),
        "got: {miss}"
    );
    assert_eq!(api_hits.load(Ordering::Acquire), 2);

    // Path traversal token MUST be rejected locally without hitting the API server.
    let evil = send_acme(
        "app.custom.example",
        "/.well-known/acme-challenge/../secret",
    );
    assert!(
        evil.starts_with("HTTP/1.1 404 Not Found\r\n"),
        "got: {evil}"
    );
    assert_eq!(
        api_hits.load(Ordering::Acquire),
        2,
        "invalid traversal token must never reach API"
    );

    // Direct API method verification as well.
    assert_eq!(
        dir.lookup_acme_http01("app.custom.example", "tok_live_98765")
            .unwrap(),
        Some("tok_live_98765.thumbprint_abc123".to_owned())
    );
    assert_eq!(
        dir.lookup_acme_http01("app.custom.example", "missing")
            .unwrap(),
        None
    );

    acme_srv.shutdown();
}

// ===========================================================================
// Test 5: AsyncRemoteSignerPool + HttpRemoteSignBackend + HttpCertFetchClient
// ===========================================================================

/// Deterministic gated backend used to verify bounded queue-full backpressure cleanly.
struct GatedSignBackend {
    state: Mutex<(usize, bool)>,
    cv: Condvar,
}

impl GatedSignBackend {
    fn new() -> Self {
        Self {
            state: Mutex::new((0, false)),
            cv: Condvar::new(),
        }
    }

    fn wait_until_entered(&self, min_entered: usize) {
        let mut st = self.state.lock().unwrap();
        while st.0 < min_entered {
            st = self.cv.wait(st).unwrap();
        }
    }

    fn release(&self) {
        let mut st = self.state.lock().unwrap();
        st.1 = true;
        self.cv.notify_all();
    }
}

impl RemoteSignBackend for GatedSignBackend {
    fn sign(&self, request: &SignRequest) -> Result<Vec<u8>, SignPoolError> {
        let mut st = self.state.lock().unwrap();
        st.0 += 1;
        self.cv.notify_all();
        while !st.1 {
            st = self.cv.wait(st).unwrap();
        }
        Ok(vec![0xab; request.payload.len() / 2])
    }
}

#[test]
fn async_remote_signer_pool_parallel_throughput_prefix_validation_backpressure_rate_limit_and_cert_fetch()
 {
    const SIMULATED_RTT: Duration = Duration::from_millis(40);
    const SIGNER_SECRET: &str = "signer-secret-token-99";
    const PRIV_KEY_SECRET: &[u8] = b"PKCS8_DER_SUPER_SECRET_PRIVATE_KEY_MATERIAL_DO_NOT_LOG";

    let active_signs = Arc::new(AtomicUsize::new(0));
    let max_concurrent_signs = Arc::new(AtomicUsize::new(0));
    let total_sign_calls = Arc::new(AtomicUsize::new(0));

    let active_bg = Arc::clone(&active_signs);
    let max_conc_bg = Arc::clone(&max_concurrent_signs);
    let total_bg = Arc::clone(&total_sign_calls);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        if req.header("authorization") != Some(&format!("Bearer {SIGNER_SECRET}")) {
            return MockHttpResponse::json(401, "Unauthorized", r#"{"error":"unauthorized"}"#);
        }

        match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/v1/internal/ingress/sign") => {
                let now_active = active_bg.fetch_add(1, Ordering::AcqRel) + 1;
                max_conc_bg.fetch_max(now_active, Ordering::AcqRel);
                total_bg.fetch_add(1, Ordering::AcqRel);

                // Verify server receives a strictly valid RFC 8446 payload.
                let body_str = String::from_utf8_lossy(&req.body);
                assert!(
                    body_str.contains("ecdsa_p256_sha256") || body_str.contains("ed25519"),
                    "unexpected sign body: {body_str}"
                );
                let payload_b64 = extract_json_string_field(&body_str, "payload_b64")
                    .expect("payload_b64 present");
                let raw_payload = base64_decode(&payload_b64).expect("valid payload_b64");
                assert!(raw_payload.len() == 130 || raw_payload.len() == 146);
                assert_eq!(&raw_payload[..64], &[0x20u8; 64]);
                assert_eq!(&raw_payload[64..98], b"TLS 1.3, server CertificateVerify\0");

                // Simulate remote signer RTT.
                thread::sleep(SIMULATED_RTT);
                active_bg.fetch_sub(1, Ordering::AcqRel);

                // Deterministic synthetic signature tagged with last transcript hash byte.
                let mut sig = vec![0x30, 0x44];
                sig.extend_from_slice(&raw_payload[98..]);
                let sig_b64 = base64_encode(&sig);
                MockHttpResponse::json(200, "OK", format!(r#"{{"signature_b64":"{sig_b64}"}}"#))
            }
            ("POST", "/v1/internal/ingress/certs/fetch") => {
                let priv_b64 = base64_encode(PRIV_KEY_SECRET);
                MockHttpResponse::json(
                    200,
                    "OK",
                    format!(
                        r#"{{"cert_chain_pem":"-----BEGIN CERTIFICATE-----\nMIIBTEST\n-----END CERTIFICATE-----\n","private_key_b64":"{priv_b64}"}}"#
                    ),
                )
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));

    // 5a. 4-worker AsyncRemoteSignerPool over HttpRemoteSignBackend:
    //     Submit 8 requests from a SINGLE reactor thread without blocking and prove
    //     parallel throughput strictly exceeds serial 1/RTT (and max concurrent RPCs >= 2).
    let client_cfg = ApiClientConfig::new(api_server.addr()).with_signer_token(SIGNER_SECRET);
    let http_backend: Arc<dyn RemoteSignBackend> =
        Arc::new(HttpRemoteSignBackend::new(client_cfg.clone()));
    let mut pool = AsyncRemoteSignerPool::start(
        AsyncRemoteSignerConfig {
            worker_threads: 4,
            max_queue_depth: 32,
            per_tenant_rate_per_sec: 0.0, // unlimited for throughput measurement
            per_tenant_burst: 32,
        },
        http_backend,
    )
    .expect("start remote signer pool");

    // First verify RFC 8446 prefix rejections BEFORE queuing (server never touched!).
    let bad_requests = vec![
        vec![0x00; 130],                       // wrong leading spaces
        b"arbitrary non-tls payload".to_vec(), // wrong length
        {
            let mut v = vec![0x20; 64];
            v.extend_from_slice(b"TLS 1.3, client CertificateVerify\0");
            v.extend_from_slice(&[0x55; 32]);
            v
        }, // client context instead of server
        {
            let mut v = build_tls13_server_cert_verify_payload(&[0x11; 32]).unwrap();
            v[97] = b'X';
            v
        }, // missing NUL separator
    ];
    for bad_payload in bad_requests {
        let err = pool
            .submit(SignRequest {
                hostname: "tls.example.com".into(),
                tenant_id: 100,
                cert_id: 1,
                scheme: RemoteSignScheme::EcdsaP256Sha256,
                payload: bad_payload,
            })
            .err()
            .expect("invalid RFC 8446 prefix must be rejected");
        assert!(matches!(
            err,
            SignPoolError::InvalidTls13ContextPrefix { .. }
        ));
    }
    assert_eq!(
        total_sign_calls.load(Ordering::Acquire),
        0,
        "rejected RFC 8446 payloads must never be sent over HTTP"
    );
    assert_eq!(pool.stats().rejected_prefix, 4);

    // Submit 8 valid TLS 1.3 requests (mix of SHA-256/SHA-384 and ECDSA/Ed25519) from ONE thread.
    let wall_start = Instant::now();
    let mut tickets = Vec::with_capacity(8);
    for i in 0..8u8 {
        let payload = if i % 2 == 0 {
            build_tls13_server_cert_verify_payload(&[i; 32]).unwrap()
        } else {
            build_tls13_server_cert_verify_payload(&[i; 48]).unwrap()
        };
        let scheme = if i % 2 == 0 {
            RemoteSignScheme::EcdsaP256Sha256
        } else {
            RemoteSignScheme::Ed25519
        };
        let ticket = pool
            .submit(SignRequest {
                hostname: "tls.example.com".into(),
                tenant_id: 100,
                cert_id: 1,
                scheme,
                payload,
            })
            .expect("non-blocking submit succeeds");
        tickets.push((i, ticket));
    }
    let submit_elapsed = wall_start.elapsed();
    assert!(
        submit_elapsed < SIMULATED_RTT,
        "single-thread submit of 8 requests must be non-blocking (elapsed={submit_elapsed:?}, rtt={SIMULATED_RTT:?})"
    );
    // Immediately after submit, at least the last ticket should still be pending (non-blocking try_recv).
    assert!(
        tickets.last().unwrap().1.try_recv().is_none(),
        "try_recv must return None immediately while RPC is still in flight"
    );

    // Collect all 8 completed signatures.
    for (i, ticket) in tickets {
        let sig = ticket
            .recv_timeout(Duration::from_secs(2))
            .expect("signature completed");
        let expected_hash_len = if i % 2 == 0 { 32 } else { 48 };
        assert_eq!(sig.len(), 2 + expected_hash_len);
        assert_eq!(sig[2], i);
    }
    let total_elapsed = wall_start.elapsed();
    let serial_floor = SIMULATED_RTT * 8; // 320ms if single-threaded sync
    assert!(
        total_elapsed < Duration::from_millis(240),
        "4-worker async pool must beat serial 1/RTT floor ({serial_floor:?}); actual={total_elapsed:?}"
    );
    let throughput_rps = 8.0 / total_elapsed.as_secs_f64();
    let serial_ceiling_rps = 1.0 / SIMULATED_RTT.as_secs_f64();
    assert!(
        throughput_rps > serial_ceiling_rps * 1.5,
        "parallel throughput ({throughput_rps:.1} req/s) must exceed 1.5x serial 1/RTT ({serial_ceiling_rps:.1} req/s)"
    );
    assert!(
        max_concurrent_signs.load(Ordering::Acquire) >= 2,
        "mock signer must observe concurrent in-flight signing RPCs (observed={})",
        max_concurrent_signs.load(Ordering::Acquire)
    );
    assert_eq!(pool.stats().completed, 8);
    pool.shutdown();

    // 5b. Queue-full backpressure + clean shutdown of queued tickets.
    let gated = Arc::new(GatedSignBackend::new());
    let mut bounded_pool = AsyncRemoteSignerPool::start(
        AsyncRemoteSignerConfig {
            worker_threads: 1,
            max_queue_depth: 2,
            per_tenant_rate_per_sec: 0.0,
            per_tenant_burst: 10,
        },
        Arc::clone(&gated) as Arc<dyn RemoteSignBackend>,
    )
    .expect("start bounded pool");

    let valid_payload = build_tls13_server_cert_verify_payload(&[0x42; 32]).unwrap();
    let mk_req = |tenant_id: u64| SignRequest {
        hostname: "q.example.com".into(),
        tenant_id,
        cert_id: 1,
        scheme: RemoteSignScheme::EcdsaP256Sha256,
        payload: valid_payload.clone(),
    };

    let t_worker = bounded_pool.submit(mk_req(1)).unwrap();
    gated.wait_until_entered(1); // Worker 0 is now blocked inside backend.sign().

    let t_q1 = bounded_pool.submit(mk_req(1)).unwrap();
    let t_q2 = bounded_pool.submit(mk_req(1)).unwrap();
    let overflow = bounded_pool.submit(mk_req(1));
    assert_eq!(
        overflow.err(),
        Some(SignPoolError::QueueFull { max_queue_depth: 2 })
    );
    assert_eq!(bounded_pool.stats().rejected_queue_full, 1);

    // Release gate -> all 3 accepted tickets finish cleanly.
    gated.release();
    assert!(t_worker.recv_timeout(Duration::from_secs(2)).is_ok());
    assert!(t_q1.recv_timeout(Duration::from_secs(2)).is_ok());
    assert!(t_q2.recv_timeout(Duration::from_secs(2)).is_ok());
    bounded_pool.shutdown();
    assert_eq!(
        bounded_pool.submit(mk_req(1)).err(),
        Some(SignPoolError::PoolShutdown)
    );

    // Shutdown with unstarted queued tickets resolves them immediately with PoolShutdown.
    let gated_shutdown = Arc::new(GatedSignBackend::new());
    let mut shutdown_pool = AsyncRemoteSignerPool::start(
        AsyncRemoteSignerConfig {
            worker_threads: 1,
            max_queue_depth: 2,
            per_tenant_rate_per_sec: 0.0,
            per_tenant_burst: 10,
        },
        Arc::clone(&gated_shutdown) as Arc<dyn RemoteSignBackend>,
    )
    .expect("start shutdown test pool");
    let t_running = shutdown_pool.submit(mk_req(1)).unwrap();
    gated_shutdown.wait_until_entered(1);
    let t_abandoned = shutdown_pool.submit(mk_req(1)).unwrap();
    // Release the running worker from a helper thread right after shutdown begins draining queue.
    let gs_rel = Arc::clone(&gated_shutdown);
    let rel_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        gs_rel.release();
    });
    shutdown_pool.shutdown();
    rel_thread.join().unwrap();
    assert!(t_running.recv_timeout(Duration::from_secs(1)).is_ok());
    assert_eq!(
        t_abandoned.recv_timeout(Duration::from_secs(1)),
        Err(SignPoolError::PoolShutdown)
    );

    // 5c. Per-tenant token-bucket rate limit (Hazard B:F4.3) with cross-tenant isolation & refill.
    let instant_backend: Arc<dyn RemoteSignBackend> =
        Arc::new(HttpRemoteSignBackend::new(client_cfg.clone()));
    let rl_pool = AsyncRemoteSignerPool::start(
        AsyncRemoteSignerConfig {
            worker_threads: 2,
            max_queue_depth: 16,
            per_tenant_rate_per_sec: 10.0,
            per_tenant_burst: 2,
        },
        instant_backend,
    )
    .expect("start rate-limited pool");

    let a1 = rl_pool.submit(mk_req(100)).expect("tenant 100 burst #1");
    let a2 = rl_pool.submit(mk_req(100)).expect("tenant 100 burst #2");
    assert_eq!(
        rl_pool.submit(mk_req(100)).err(),
        Some(SignPoolError::RateLimited { tenant_id: 100 }),
        "3rd immediate request for tenant 100 must be rate limited"
    );

    // Independent tenant 200 MUST NOT be starved by tenant 100!
    let b1 = rl_pool
        .submit(mk_req(200))
        .expect("tenant 200 has its own independent token bucket");
    assert!(a1.recv_timeout(Duration::from_secs(2)).is_ok());
    assert!(a2.recv_timeout(Duration::from_secs(2)).is_ok());
    assert!(b1.recv_timeout(Duration::from_secs(2)).is_ok());

    // After 120ms (>= 1/10s refill interval), tenant 100 refills 1 token and succeeds again.
    thread::sleep(Duration::from_millis(120));
    let a3 = rl_pool
        .submit(mk_req(100))
        .expect("tenant 100 bucket refilled");
    assert!(a3.recv_timeout(Duration::from_secs(2)).is_ok());
    assert_eq!(rl_pool.stats().rejected_rate_limited, 1);
    drop(rl_pool); // Exercises clean RAII Drop shutdown!

    // 5d. HttpCertFetchClient auth enforcement + Debug private key redaction.
    let unauth_cert_client = HttpCertFetchClient::new(ApiClientConfig::new(api_server.addr()));
    assert!(matches!(
        unauth_cert_client.fetch_cert("tls.example.com", 100, 1),
        Err(ApiClientError::ApiError { status: 401, .. })
    ));

    let cert_client = HttpCertFetchClient::new(client_cfg);
    let cert = cert_client
        .fetch_cert("TLS.EXAMPLE.COM.", 100, 1)
        .expect("authorized cert fetch succeeds");
    assert_eq!(cert.hostname, "tls.example.com");
    assert_eq!(cert.tenant_id, 100);
    assert_eq!(cert.cert_id, 1);
    assert!(cert.cert_chain_pem.contains("BEGIN CERTIFICATE"));
    assert_eq!(cert.private_key_bytes(), PRIV_KEY_SECRET);

    let dbg = format!("{cert:?}");
    assert!(
        dbg.contains("REDACTED"),
        "Debug output must show redaction: {dbg}"
    );
    assert!(
        !dbg.contains("PKCS8_DER_SUPER_SECRET"),
        "Debug output must NEVER leak private key bytes: {dbg}"
    );
    assert!(
        !dbg.contains(&base64_encode(PRIV_KEY_SECRET)),
        "Debug output must NEVER leak base64 private key: {dbg}"
    );
}

fn extract_json_string_field(json_str: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = json_str.find(&needle)? + needle.len();
    let end = json_str[start..].find('"')? + start;
    Some(json_str[start..end].to_owned())
}

// ===========================================================================
// Test 6: Internal Network Alias Lookup (`GET /v1/internal/aliases`)
// ===========================================================================

#[test]
fn lookup_network_alias_resolves_job_id_and_handles_404_and_auth() {
    let mut table: HashMap<(u64, String), String> = HashMap::new();
    table.insert((100, "db-primary".into()), "1:42".into());
    table.insert((100, "api v2/blue".into()), "3:9001".into());
    let table = Arc::new(table);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/v1/internal/aliases");
        if req.header("authorization") != Some("Bearer alias-secret") {
            return MockHttpResponse::json(401, "Unauthorized", r#"{"error":"unauthorized"}"#);
        }
        let net_id: u64 = req
            .query_param("network_id")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let alias = req.query_param("alias").unwrap_or_default();
        if let Some(job_id) = table.get(&(net_id, alias)) {
            MockHttpResponse::json(200, "OK", format!(r#"{{"job_id":"{job_id}"}}"#))
        } else {
            MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#)
        }
    }));

    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        ApiClientConfig::new(api_server.addr()).with_bearer_token("alias-secret"),
    ));

    assert_eq!(
        dir.lookup_network_alias(100, "db-primary").unwrap(),
        Some(JobId::new(1, 42))
    );
    assert_eq!(
        dir.lookup_network_alias(100, "api v2/blue").unwrap(),
        Some(JobId::new(3, 9001))
    );
    assert_eq!(dir.lookup_network_alias(100, "missing").unwrap(), None);
    assert_eq!(dir.lookup_network_alias(999, "db-primary").unwrap(), None);
    assert!(matches!(
        dir.lookup_network_alias(100, "   "),
        Err(ApiClientError::InvalidInput(_))
    ));

    // Missing bearer token fails with 401.
    let unauth_dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        ApiClientConfig::new(api_server.addr()),
    ));
    assert!(matches!(
        unauth_dir.lookup_network_alias(100, "db-primary"),
        Err(ApiClientError::ApiError { status: 401, .. })
    ));
}

#[test]
fn wakeup_service_serializes_queued_wait_false_and_clamps_timeout_ms() {
    let seen_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_bg = Arc::clone(&seen_bodies);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/v1/internal/ingress/wakeup");
        seen_bg
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(&req.body).into_owned());
        MockHttpResponse::json(202, "Accepted", r#"{"directory_version":5}"#)
    }));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        api_cfg.clone(),
    )));
    let wakeup = ApiReplicaWakeup::new(api_cfg, dir);

    // demand.wait <= MAX_WAKE_DEMAND_TTL -> timeout_ms uses demand.wait verbatim.
    let v1 = wakeup
        .wakeup_service(
            "svc-demand",
            WakeDemand {
                queued: 8,
                wait: Duration::from_millis(750),
            },
        )
        .expect("wakeup with shorter demand wait");
    assert_eq!(v1, 5);

    let v2 = wakeup
        .wakeup_service(
            "svc-demand",
            WakeDemand {
                queued: 16,
                wait: Duration::from_millis(5_000),
            },
        )
        .expect("wakeup with longer demand wait");
    assert_eq!(v2, 5);

    // demand.wait > MAX_WAKE_DEMAND_TTL -> clamped to 60s.
    let v3 = wakeup
        .wakeup_service(
            "svc-demand",
            WakeDemand {
                queued: 32,
                wait: Duration::from_secs(120),
            },
        )
        .expect("wakeup clamped to MAX_WAKE_DEMAND_TTL");
    assert_eq!(v3, 5);

    let bodies = seen_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    assert!(
        bodies[0].contains("\"queued\":8")
            && bodies[0].contains("\"timeout_ms\":750")
            && bodies[0].contains("\"wait\":false"),
        "expected queued=8, timeout_ms=750, wait=false; got {}",
        bodies[0]
    );
    assert!(
        bodies[1].contains("\"queued\":16")
            && bodies[1].contains("\"timeout_ms\":5000")
            && bodies[1].contains("\"wait\":false"),
        "expected queued=16, timeout_ms=5000, wait=false; got {}",
        bodies[1]
    );
    let expected_cap = format!("\"timeout_ms\":{}", MAX_WAKE_DEMAND_TTL.as_millis());
    assert!(
        bodies[2].contains("\"queued\":32")
            && bodies[2].contains(&expected_cap)
            && bodies[2].contains("\"wait\":false"),
        "expected queued=32, {expected_cap}, wait=false; got {}",
        bodies[2]
    );
}

// ===========================================================================
// Test 7: Non-Blocking Wakeup Protocol Edge Cases & Response Validation
// ===========================================================================

#[test]
fn wakeup_service_rejects_200_missing_version_and_non_integer_version() {
    let phase = Arc::new(AtomicUsize::new(0));
    let phase_bg = Arc::clone(&phase);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/v1/internal/ingress/wakeup");
        match phase_bg.fetch_add(1, Ordering::AcqRel) {
            0 => MockHttpResponse::json(200, "OK", r#"{"directory_version":5}"#),
            1 => MockHttpResponse::json(202, "Accepted", r#"{}"#),
            2 => MockHttpResponse::json(202, "Accepted", r#"{"directory_version":"5"}"#),
            3 => MockHttpResponse::json(202, "Accepted", r#"{"directory_version":-1}"#),
            _ => MockHttpResponse::json(202, "Accepted", r#"{"directory_version":5.5}"#),
        }
    }));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        api_cfg.clone(),
    )));
    let wakeup = ApiReplicaWakeup::new(api_cfg, dir);
    let demand = WakeDemand {
        queued: 1,
        wait: Duration::from_secs(5),
    };

    for case in [
        "200 OK",
        "202 without directory_version",
        "202 with string directory_version",
        "202 with negative directory_version",
        "202 with float directory_version",
    ] {
        let err = wakeup
            .wakeup_service("svc-parse", demand)
            .expect_err(&format!("{case} must be rejected"));
        assert!(
            matches!(err, ApiClientError::InvalidResponse(_)),
            "{case}: expected InvalidResponse, got {err:?}"
        );
    }
}

#[test]
fn scale_from_zero_wakeup_202_higher_version_reconciles_without_long_poll() {
    let backend = MockProxyV2Backend::start("RACE_OK");
    let backend_addr = backend.addr;

    let ready = Arc::new(AtomicBool::new(false));
    let hub = Arc::new(MockVersionHub::new(10));

    let ready_bg = Arc::clone(&ready);
    let hub_bg = Arc::clone(&hub);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let ver = hub_bg.version();
                let ep = ready_bg.load(Ordering::Acquire).then_some(backend_addr);
                MockHttpResponse::json(
                    200,
                    "OK",
                    replica_pool_lookup_json("race.apps.rvisor.local", "svc-race", ver, ep),
                )
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                // Replica became ready between the edge's last lookup (v10) and this POST (v11).
                ready_bg.store(true, Ordering::Release);
                hub_bg.set_version(11);
                MockHttpResponse::json(202, "Accepted", r#"{"directory_version":11}"#)
            }
            ("GET", "/v1/internal/ingress/version") => {
                // Never answer during the test (unblocks only when hub shuts down on Drop).
                let _ = hub_bg.wait_after(u64::MAX, Duration::from_secs(30));
                MockHttpResponse::json(200, "OK", r#"{"directory_version":11}"#)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _hub_guard = ShutdownHubOnDrop(Arc::clone(&hub));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start proxy");
    let proxy_addr = proxy.local_addr();

    let reply = send_sni_and_read_reply(proxy_addr, "race.apps.rvisor.local");
    assert_eq!(reply, b"RACE_OK");
    assert_eq!(backend.hits(), 1);
    assert_eq!(dir.directory_version(), 11);
    assert_eq!(
        hub.calls.load(Ordering::Acquire),
        0,
        "immediate refresh from higher 202 version must serve without long-poll"
    );
    assert_eq!(wakeup.watcher().watched_count(), 0);
    assert_eq!(coord.hold_stats(), HoldStats::default());

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}

#[test]
fn scale_from_zero_too_many_waiters_fallback_refreshes_and_serves() {
    let backend = MockProxyV2Backend::start("FALLBACK_OK");
    let backend_addr = backend.addr;

    let ready = Arc::new(AtomicBool::new(false));
    let version_calls = Arc::new(AtomicUsize::new(0));

    let ready_bg = Arc::clone(&ready);
    let version_calls_bg = Arc::clone(&version_calls);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let is_ready = ready_bg.load(Ordering::Acquire);
                let ver = if is_ready { 31 } else { 30 };
                let ep = is_ready.then_some(backend_addr);
                MockHttpResponse::json(
                    200,
                    "OK",
                    replica_pool_lookup_json("tmw.apps.rvisor.local", "svc-tmw", ver, ep),
                )
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                MockHttpResponse::json(202, "Accepted", r#"{"directory_version":30}"#)
            }
            ("GET", "/v1/internal/ingress/version") => {
                version_calls_bg.fetch_add(1, Ordering::AcqRel);
                // Make replica ready once the edge hits the waiter cap so the fallback refresh finds it.
                ready_bg.store(true, Ordering::Release);
                MockHttpResponse::json(
                    503,
                    "Service Unavailable",
                    r#"{"error":"too_many_waiters","directory_version":30}"#,
                )
                .with_header("Retry-After", "1")
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start proxy");
    let proxy_addr = proxy.local_addr();

    let reply = send_sni_and_read_reply(proxy_addr, "tmw.apps.rvisor.local");
    assert_eq!(reply, b"FALLBACK_OK");
    assert_eq!(backend.hits(), 1);
    assert!(
        version_calls.load(Ordering::Acquire) >= 1,
        "expected at least one too_many_waiters response before fallback refresh"
    );
    assert_eq!(dir.directory_version(), 31);
    assert_eq!(coord.hold_stats(), HoldStats::default());

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}

#[test]
fn scale_from_zero_wake_post_failure_fails_held_requests_immediately() {
    let version_calls = Arc::new(AtomicUsize::new(0));
    let version_calls_bg = Arc::clone(&version_calls);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => MockHttpResponse::json(
                200,
                "OK",
                replica_pool_lookup_json("fail.apps.rvisor.local", "svc-fail", 50, None),
            ),
            ("POST", "/v1/internal/ingress/wakeup") => MockHttpResponse::json(
                503,
                "Service Unavailable",
                r#"{"error":"wakeup_rejected","directory_version":50}"#,
            ),
            ("GET", "/v1/internal/ingress/version") => {
                version_calls_bg.fetch_add(1, Ordering::AcqRel);
                MockHttpResponse::json(200, "OK", r#"{"directory_version":50}"#)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(15),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start proxy");
    let proxy_addr = proxy.local_addr();

    // Direct coordinator call verifies the exact WakeupFailed error returned promptly.
    let resolved = dir
        .resolve_hostname("fail.apps.rvisor.local")
        .expect("resolve failing service");
    let ctx = RequestContext::from_client_addr("198.51.100.1:40000".parse().unwrap());
    let started_direct = Instant::now();
    let direct_err = coord
        .acquire_or_hold(&resolved.pool, 64, &ctx)
        .err()
        .expect("wake post failure must return WakeupFailed");
    assert!(
        started_direct.elapsed() < Duration::from_secs(3),
        "direct hold must fail immediately on wake error, elapsed={:?}",
        started_direct.elapsed()
    );
    match direct_err {
        ScaleFromZeroError::WakeupFailed(msg) => {
            assert!(
                msg.contains("wakeup_rejected"),
                "expected wake error code in message, got {msg}"
            );
        }
        other => panic!("expected WakeupFailed, got {other:?}"),
    }

    // End-to-end through ProxyTierServer also fails immediately with TLS alert.
    let started = Instant::now();
    let reply = send_sni_and_read_reply(proxy_addr, "fail.apps.rvisor.local");
    let elapsed = started.elapsed();

    assert_eq!(reply, TLS_ALERT_FATAL_INTERNAL_ERROR);
    assert!(
        elapsed < Duration::from_secs(3),
        "held request must fail immediately on wake error, not at 15s hold deadline (elapsed={elapsed:?})"
    );
    assert_eq!(coord.hold_stats(), HoldStats::default());
    assert_eq!(version_calls.load(Ordering::Acquire), 0);
    assert_eq!(wakeup.watcher().watched_count(), 0);

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}

#[test]
fn scale_from_zero_two_cold_services_share_single_version_long_poll() {
    let backend_a = MockProxyV2Backend::start("ALPHA_OK");
    let backend_b = MockProxyV2Backend::start("BETA_OK");
    let addr_a = backend_a.addr;
    let addr_b = backend_b.addr;

    let ready_a = Arc::new(AtomicBool::new(false));
    let ready_b = Arc::new(AtomicBool::new(false));
    let hub = Arc::new(MockVersionHub::new(10));
    let wake_count = Arc::new(AtomicUsize::new(0));

    let ready_a_bg = Arc::clone(&ready_a);
    let ready_b_bg = Arc::clone(&ready_b);
    let hub_bg = Arc::clone(&hub);
    let wake_count_bg = Arc::clone(&wake_count);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                let ver = hub_bg.version();
                match host.as_str() {
                    "alpha.apps.rvisor.local" => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json(
                            "alpha.apps.rvisor.local",
                            "svc-alpha",
                            ver,
                            ready_a_bg.load(Ordering::Acquire).then_some(addr_a),
                        ),
                    ),
                    "beta.apps.rvisor.local" => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json(
                            "beta.apps.rvisor.local",
                            "svc-beta",
                            ver,
                            ready_b_bg.load(Ordering::Acquire).then_some(addr_b),
                        ),
                    ),
                    _ => MockHttpResponse::json(
                        404,
                        "Not Found",
                        format!(r#"{{"error":"not_found","directory_version":{ver}}}"#),
                    ),
                }
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                wake_count_bg.fetch_add(1, Ordering::AcqRel);
                let ver = hub_bg.version();
                MockHttpResponse::json(202, "Accepted", format!(r#"{{"directory_version":{ver}}}"#))
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let timeout_ms: u64 = req
                    .query_param("timeout_ms")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(5_000);
                let ver = hub_bg.wait_after(after, Duration::from_millis(timeout_ms));
                MockHttpResponse::json(200, "OK", format!(r#"{{"directory_version":{ver}}}"#))
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _hub_guard = ShutdownHubOnDrop(Arc::clone(&hub));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let watcher = Arc::new(DirectoryVersionWatcher::new(
        api_cfg.clone(),
        Arc::clone(&dir),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::with_watcher(
        api_cfg,
        Arc::clone(&dir),
        Arc::clone(&watcher),
    ));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start proxy");
    let proxy_addr = proxy.local_addr();

    let h_a = thread::spawn(move || send_sni_and_read_reply(proxy_addr, "alpha.apps.rvisor.local"));
    let h_b = thread::spawn(move || send_sni_and_read_reply(proxy_addr, "beta.apps.rvisor.local"));

    wait_for(
        Duration::from_secs(5),
        "both cold services held and single version poll active",
        || {
            coord.hold_stats().global_held_conns == 2
                && wake_count.load(Ordering::Acquire) == 2
                && watcher.watched_count() == 2
                && hub.active.load(Ordering::Acquire) == 1
        },
    );

    // Wake alpha first while beta stays cold.
    ready_a.store(true, Ordering::Release);
    hub.set_version(11);
    assert_eq!(h_a.join().unwrap(), b"ALPHA_OK");

    // Wait for watcher to park on the next version poll for beta alone.
    wait_for(
        Duration::from_secs(5),
        "alpha unwatched and version poll active for beta",
        || {
            !watcher.is_watching("svc-alpha")
                && watcher.is_watching("svc-beta")
                && hub.calls.load(Ordering::Acquire) >= 2
                && hub.active.load(Ordering::Acquire) == 1
        },
    );

    // Now wake beta.
    ready_b.store(true, Ordering::Release);
    hub.set_version(12);
    assert_eq!(h_b.join().unwrap(), b"BETA_OK");

    assert_eq!(
        hub.max_concurrent.load(Ordering::Acquire),
        1,
        "edge must never issue more than one concurrent version request"
    );
    assert_eq!(backend_a.hits(), 1);
    assert_eq!(backend_b.hits(), 1);
    assert_eq!(coord.hold_stats(), HoldStats::default());

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}

#[test]
fn scale_from_zero_hold_deadline_times_out_and_unwatches_service() {
    let hub = Arc::new(MockVersionHub::new(40));
    let hub_bg = Arc::clone(&hub);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let ver = hub_bg.version();
                MockHttpResponse::json(
                    200,
                    "OK",
                    replica_pool_lookup_json("timeout.apps.rvisor.local", "svc-timeout", ver, None),
                )
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                let ver = hub_bg.version();
                MockHttpResponse::json(202, "Accepted", format!(r#"{{"directory_version":{ver}}}"#))
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let timeout_ms: u64 = req
                    .query_param("timeout_ms")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(5_000);
                let ver = hub_bg.wait_after(after, Duration::from_millis(timeout_ms));
                MockHttpResponse::json(200, "OK", format!(r#"{{"directory_version":{ver}}}"#))
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _hub_guard = ShutdownHubOnDrop(Arc::clone(&hub));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_millis(150),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start proxy");
    let proxy_addr = proxy.local_addr();

    let resolved = dir
        .resolve_hostname("timeout.apps.rvisor.local")
        .expect("resolve timeout service");
    let ctx = RequestContext::from_client_addr("198.51.100.2:40000".parse().unwrap());
    let err = coord
        .acquire_or_hold(&resolved.pool, 64, &ctx)
        .err()
        .expect("hold must time out with ColdStartTimeout");
    assert_eq!(err, ScaleFromZeroError::ColdStartTimeout);

    let reply = send_sni_and_read_reply(proxy_addr, "timeout.apps.rvisor.local");
    assert_eq!(reply, TLS_ALERT_FATAL_INTERNAL_ERROR);
    assert_eq!(coord.hold_stats(), HoldStats::default());

    wait_for(
        Duration::from_secs(2),
        "timed-out service to be removed from watcher",
        || !wakeup.watcher().is_watching("svc-timeout") && wakeup.watcher().watched_count() == 0,
    );

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}

#[test]
fn idle_edge_stops_sending_version_requests_after_served_and_timed_out_holds() {
    let backend = MockProxyV2Backend::start("SERVED_OK");
    let backend_addr = backend.addr;

    let served_ready = Arc::new(AtomicBool::new(false));
    let hub = Arc::new(MockVersionHub::new(60));

    let served_ready_bg = Arc::clone(&served_ready);
    let hub_bg = Arc::clone(&hub);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                let ver = hub_bg.version();
                match host.as_str() {
                    "served.apps.rvisor.local" => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json(
                            "served.apps.rvisor.local",
                            "svc-served",
                            ver,
                            served_ready_bg
                                .load(Ordering::Acquire)
                                .then_some(backend_addr),
                        ),
                    ),
                    "idle-to.apps.rvisor.local" => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json(
                            "idle-to.apps.rvisor.local",
                            "svc-idle-to",
                            ver,
                            None,
                        ),
                    ),
                    _ => MockHttpResponse::json(
                        404,
                        "Not Found",
                        format!(r#"{{"error":"not_found","directory_version":{ver}}}"#),
                    ),
                }
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                let ver = hub_bg.version();
                MockHttpResponse::json(202, "Accepted", format!(r#"{{"directory_version":{ver}}}"#))
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let timeout_ms: u64 = req
                    .query_param("timeout_ms")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(5_000);
                let ver = hub_bg.wait_after(after, Duration::from_millis(timeout_ms));
                MockHttpResponse::json(200, "OK", format!(r#"{{"directory_version":{ver}}}"#))
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _hub_guard = ShutdownHubOnDrop(Arc::clone(&hub));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(5),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start proxy");
    let proxy_addr = proxy.local_addr();

    // Before any cold hold, no version requests are sent.
    assert_eq!(hub.calls.load(Ordering::Acquire), 0);

    // 1. Served hold: wake -> version bump -> served -> watcher becomes idle.
    let h = thread::spawn(move || send_sni_and_read_reply(proxy_addr, "served.apps.rvisor.local"));
    wait_for(
        Duration::from_secs(5),
        "served hold active and version poll parked",
        || coord.hold_stats().global_held_conns == 1 && hub.active.load(Ordering::Acquire) == 1,
    );
    served_ready.store(true, Ordering::Release);
    hub.set_version(61);
    assert_eq!(h.join().unwrap(), b"SERVED_OK");

    // Once watched_count() == 0 AND active == 0, the watcher loop has finished its last HTTP
    // call and either already parked on its condvar or is about to re-check watched.is_empty()
    // before issuing any request. With no new watch() calls, it is impossible for another
    // /v1/internal/ingress/version request to fire, so observing zero increment over 150ms
    // cannot flake even on a slow scheduler.
    wait_for(
        Duration::from_secs(2),
        "watcher idle after served hold",
        || wakeup.watcher().watched_count() == 0 && hub.active.load(Ordering::Acquire) == 0,
    );
    let calls_after_served = hub.calls.load(Ordering::Acquire);
    assert!(calls_after_served >= 1);
    thread::sleep(Duration::from_millis(150));
    assert_eq!(
        hub.calls.load(Ordering::Acquire),
        calls_after_served,
        "idle edge must send no version requests after served hold"
    );

    // 2. Timed-out hold (direct short watch deadline): expires and watcher returns to idle.
    //    `watch` starts with `refreshed_at = None` so the watcher waits until the initial
    //    refresh records the per-service baseline version before polling.
    wakeup
        .watcher()
        .watch("svc-idle-to", Instant::now() + Duration::from_millis(120));
    wakeup.watcher().refresh_service("svc-idle-to");
    wait_for(
        Duration::from_secs(2),
        "version poll started for short watch",
        || hub.calls.load(Ordering::Acquire) > calls_after_served,
    );
    wait_for(
        Duration::from_secs(2),
        "watcher idle after timed-out watch",
        || wakeup.watcher().watched_count() == 0 && hub.active.load(Ordering::Acquire) == 0,
    );
    let calls_after_timeout = hub.calls.load(Ordering::Acquire);
    thread::sleep(Duration::from_millis(150));
    assert_eq!(
        hub.calls.load(Ordering::Acquire),
        calls_after_timeout,
        "idle edge must send no version requests after timed-out hold"
    );

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}

#[test]
fn api_ingress_directory_reconciles_and_clears_pool_hold_settings() {
    let phase = Arc::new(AtomicUsize::new(1));
    let phase_bg = Arc::clone(&phase);

    let server = MockApiServer::start(Arc::new(move |_req| {
        let (ver, extra) = match phase_bg.load(Ordering::Acquire) {
            1 => (1, r#""hold_timeout_ms": 2500, "max_held": 12,"#),
            2 => (2, r#""hold_timeout_ms": 9000, "max_held": 3,"#),
            _ => (3, ""),
        };
        let body = format!(
            r#"{{
                "routable": true,
                "hostname": "hold-reconcile.example.com",
                "directory_version": {ver},
                "tenant_id": 100,
                "domain_kind": "custom",
                "exposure_mode": "dedicated_url",
                "cert_id": 9,
                "cert_tenant_id": 100,
                "ownership_state": "verified",
                "target": {{
                    "kind": "replica_pool",
                    "service_id": "svc-hold-reconcile",
                    "tenant_id": 100,
                    "network_id": 200,
                    "balancing_policy": "least_in_flight",
                    "scale_from_zero": true,
                    "drain_timeout_ms": 5000,
                    {extra}
                    "replicas": []
                }}
            }}"#
        );
        MockHttpResponse::json(200, "OK", body)
    }));

    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        server.addr(),
    )));

    // Phase 1: new pool gets initial hold settings.
    let res1 = dir
        .resolve_hostname("hold-reconcile.example.com")
        .expect("phase 1 resolve");
    assert_eq!(res1.pool.hold_timeout(), Some(Duration::from_millis(2500)));
    assert_eq!(res1.pool.max_held(), Some(12));

    // Phase 2: existing pool updates hold settings in place.
    phase.store(2, Ordering::Release);
    dir.invalidate_hostname("hold-reconcile.example.com");
    let res2 = dir
        .resolve_hostname("hold-reconcile.example.com")
        .expect("phase 2 resolve");
    assert!(Arc::ptr_eq(&res1.pool, &res2.pool));
    assert_eq!(res2.pool.hold_timeout(), Some(Duration::from_millis(9000)));
    assert_eq!(res2.pool.max_held(), Some(3));

    // Phase 3: omitted fields clear both hold settings back to None.
    phase.store(3, Ordering::Release);
    dir.invalidate_hostname("hold-reconcile.example.com");
    let res3 = dir
        .resolve_hostname("hold-reconcile.example.com")
        .expect("phase 3 resolve");
    assert!(Arc::ptr_eq(&res1.pool, &res3.pool));
    assert_eq!(res3.pool.hold_timeout(), None);
    assert_eq!(res3.pool.max_held(), None);
}

#[test]
fn api_replica_wakeup_clamps_wait_to_max_wake_demand_ttl() {
    assert_eq!(MAX_WAKE_DEMAND_TTL, Duration::from_secs(60));

    let seen_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_bg = Arc::clone(&seen_bodies);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/v1/internal/ingress/wakeup");
        seen_bg
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(&req.body).into_owned());
        MockHttpResponse::json(202, "Accepted", r#"{"directory_version":6}"#)
    }));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        api_cfg.clone(),
    )));
    let wakeup = ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir));

    let ver = wakeup
        .wakeup_service(
            "svc-clamp-wait",
            WakeDemand {
                queued: 4,
                wait: Duration::from_secs(3600),
            },
        )
        .expect("one-hour demand wait must clamp cleanly");
    assert_eq!(ver, 6);
    assert_eq!(dir.directory_version(), 6);

    let bodies = seen_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    assert!(
        bodies[0].contains("\"queued\":4")
            && bodies[0].contains("\"timeout_ms\":60000")
            && bodies[0].contains("\"wait\":false"),
        "expected queued=4, timeout_ms=60000, wait=false; got {}",
        bodies[0]
    );
}

#[test]
fn api_ingress_directory_invalid_hold_settings_does_not_poison_pool_or_cache() {
    let phase = Arc::new(AtomicUsize::new(1));
    let phase_bg = Arc::clone(&phase);

    let server = MockApiServer::start(Arc::new(move |req| {
        let host = req
            .query_param("host")
            .unwrap_or_else(|| "good-hold.example.com".to_owned());
        let (ver, extra) = if host == "bad-hold.example.com" {
            (2, r#""hold_timeout_ms": 0, "max_held": 12,"#)
        } else {
            match phase_bg.load(Ordering::Acquire) {
                1 => (1, r#""hold_timeout_ms": 2500, "max_held": 12,"#),
                2 => (3, r#""hold_timeout_ms": 2500, "max_held": 0,"#),
                _ => (4, r#""hold_timeout_ms": 4000, "max_held": 2048,"#),
            }
        };
        let body = format!(
            r#"{{
                "routable": true,
                "hostname": "{host}",
                "directory_version": {ver},
                "tenant_id": 100,
                "domain_kind": "custom",
                "exposure_mode": "dedicated_url",
                "cert_id": 9,
                "cert_tenant_id": 100,
                "ownership_state": "verified",
                "target": {{
                    "kind": "replica_pool",
                    "service_id": "svc-hold-iso",
                    "tenant_id": 100,
                    "network_id": 200,
                    "balancing_policy": "least_in_flight",
                    "scale_from_zero": true,
                    "drain_timeout_ms": 5000,
                    {extra}
                    "replicas": []
                }}
            }}"#
        );
        MockHttpResponse::json(200, "OK", body)
    }));

    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        server.addr(),
    )));

    // Phase 1: valid lookup reconciles pool and populates positive cache.
    let res1 = dir
        .resolve_hostname("good-hold.example.com")
        .expect("phase 1 resolve");
    assert_eq!(res1.pool.hold_timeout(), Some(Duration::from_millis(2500)));
    assert_eq!(res1.pool.max_held(), Some(12));
    assert_eq!(dir.cache_len(), 1);

    // Invalid lookup on another host targeting the same service fails only that lookup,
    // does not write to the negative cache, and leaves the existing pool and cache intact.
    assert_eq!(
        dir.resolve_hostname("bad-hold.example.com").err(),
        Some(IngressResolveError::Unavailable)
    );
    assert_eq!(dir.cache_len(), 1);
    assert!(
        dir.resolve_hostname_cached("bad-hold.example.com")
            .is_none()
    );
    assert!(matches!(
        dir.resolve_hostname_cached("good-hold.example.com"),
        Some(Ok(_))
    ));
    assert_eq!(res1.pool.hold_timeout(), Some(Duration::from_millis(2500)));
    assert_eq!(res1.pool.max_held(), Some(12));

    // Phase 2: invalid refresh for the same host also leaves the pool untouched and uncached.
    phase.store(2, Ordering::Release);
    dir.invalidate_hostname("good-hold.example.com");
    assert_eq!(
        dir.resolve_hostname("good-hold.example.com").err(),
        Some(IngressResolveError::Unavailable)
    );
    assert_eq!(dir.cache_len(), 0);
    assert_eq!(res1.pool.hold_timeout(), Some(Duration::from_millis(2500)));
    assert_eq!(res1.pool.max_held(), Some(12));

    // Phase 3: recovery with a value above max_held_per_service_cap succeeds (accepted, clamped later).
    phase.store(3, Ordering::Release);
    let res3 = dir
        .resolve_hostname("good-hold.example.com")
        .expect("phase 3 recovery");
    assert!(Arc::ptr_eq(&res1.pool, &res3.pool));
    assert_eq!(res3.pool.hold_timeout(), Some(Duration::from_millis(4000)));
    assert_eq!(res3.pool.max_held(), Some(2048));
    assert!(2048 > ScaleFromZeroConfig::default().max_held_per_service_cap);
}

/// Deterministic gate for `GET /v1/internal/ingress/version` polls.
///
/// Each incoming poll records its `after` query value, signals the test thread, and blocks
/// until the test explicitly supplies the answer for that poll index (or shuts the gate down).
struct GatedVersionPolls {
    state: Mutex<GatedVersionPollsState>,
    cv: Condvar,
}

struct GatedVersionPollsState {
    arrived_after: Vec<u64>,
    answers: HashMap<usize, u64>,
    shutdown: bool,
}

impl GatedVersionPolls {
    fn new() -> Self {
        Self {
            state: Mutex::new(GatedVersionPollsState {
                arrived_after: Vec::new(),
                answers: HashMap::new(),
                shutdown: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn handle_poll(&self, after: u64) -> u64 {
        let mut st = self.state.lock().unwrap();
        let idx = st.arrived_after.len();
        st.arrived_after.push(after);
        self.cv.notify_all();
        while !st.shutdown && !st.answers.contains_key(&idx) {
            st = self.cv.wait(st).unwrap();
        }
        st.answers.get(&idx).copied().unwrap_or(after)
    }

    fn wait_for_poll(&self, idx: usize, timeout: Duration) -> u64 {
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        while st.arrived_after.len() <= idx {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| {
                    panic!(
                        "timed out waiting for version poll #{idx}; arrived={:?}",
                        st.arrived_after
                    )
                });
            let (next, _) = self.cv.wait_timeout(st, rem).unwrap();
            st = next;
        }
        st.arrived_after[idx]
    }

    fn answer_poll(&self, idx: usize, version: u64) {
        let mut st = self.state.lock().unwrap();
        st.answers.insert(idx, version);
        self.cv.notify_all();
    }

    fn shutdown(&self) {
        let mut st = self.state.lock().unwrap();
        st.shutdown = true;
        self.cv.notify_all();
    }
}

struct ShutdownGatedPollsOnDrop(Arc<GatedVersionPolls>);

impl Drop for ShutdownGatedPollsOnDrop {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

#[test]
fn watcher_per_service_refreshed_at_survives_unrelated_lookup_version_bump() {
    // Regression test for the lost-update race where an unrelated lookup raises the
    // process-wide `directory_version` while a watched cold service is still at an older
    // version. Every transition is ordered by an explicit synchronous call or Condvar gate
    // rather than wall-clock timing:
    //
    // - Gate 0: synchronous `resolve_hostname("alpha...")` populates `svc-alpha` at version 1.
    // - Gate 1: synchronous `ensure_replica("svc-alpha", ...)` posts the wake (202, v1),
    //   registers the watch, and runs the inline refresh (recording `refreshed_at = Some(1)`).
    //   `polls.wait_for_poll(0, ...)` then blocks until poll #0 arrives at the mock and parks
    //   inside `GatedVersionPolls::handle_poll`.
    // - Gate 2: because poll #0 cannot return until `polls.answer_poll(0, ...)` is called,
    //   making `svc-alpha` ready at version 2 and synchronously resolving `"beta..."` through
    //   the same `ApiIngressDirectory` is guaranteed to raise `dir.directory_version()` to 2
    //   BEFORE poll #0 finishes.
    // - Gate 3: `polls.answer_poll(0, 1)` releases poll #0 as a timeout (`{"directory_version":1}`),
    //   and `polls.wait_for_poll(1, ...)` blocks until the watcher loops and parks poll #1.
    //   Because Gate 2 already completed, poll #1 is guaranteed to observe `dir.directory_version() == 2`
    //   yet must still send `after=1` from `svc-alpha`'s per-service `refreshed_at`.
    // - Gate 4: `polls.answer_poll(1, 2)` releases poll #1 with version 2, and `refresh_events`
    //   blocks on a Condvar until the refresh callback fires for `svc-alpha` with its ready
    //   replica visible in the pool.
    let backend_a_addr: SocketAddr = "127.0.0.1:41001".parse().unwrap();

    let mock_version = Arc::new(AtomicU64::new(1));
    let a_ready = Arc::new(AtomicBool::new(false));
    let polls = Arc::new(GatedVersionPolls::new());

    let mock_version_bg = Arc::clone(&mock_version);
    let a_ready_bg = Arc::clone(&a_ready);
    let polls_bg = Arc::clone(&polls);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                let ver = mock_version_bg.load(Ordering::Acquire);
                match host.as_str() {
                    "alpha.apps.rvisor.local" => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json(
                            "alpha.apps.rvisor.local",
                            "svc-alpha",
                            ver,
                            a_ready_bg.load(Ordering::Acquire).then_some(backend_a_addr),
                        ),
                    ),
                    "beta.apps.rvisor.local" => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json("beta.apps.rvisor.local", "svc-beta", ver, None),
                    ),
                    _ => MockHttpResponse::json(
                        404,
                        "Not Found",
                        format!(r#"{{"error":"not_found","directory_version":{ver}}}"#),
                    ),
                }
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                let ver = mock_version_bg.load(Ordering::Acquire);
                MockHttpResponse::json(202, "Accepted", format!(r#"{{"directory_version":{ver}}}"#))
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let answer = polls_bg.handle_poll(after);
                MockHttpResponse::json(200, "OK", format!(r#"{{"directory_version":{answer}}}"#))
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    // Declared after `api_server` and before `wakeup` so drop order is:
    // 1. `wakeup` stops and joins the watcher thread;
    // 2. `_polls_guard` unblocks any parked mock handler;
    // 3. `api_server` joins its threads.
    let _polls_guard = ShutdownGatedPollsOnDrop(Arc::clone(&polls));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir));

    let refresh_events = Arc::new((Mutex::new(Vec::<(String, usize)>::new()), Condvar::new()));
    let refresh_events_cb = Arc::clone(&refresh_events);
    let dir_cb = Arc::clone(&dir);
    wakeup.watcher().set_on_refresh(Arc::new(move |svc_id| {
        let ready_count = dir_cb
            .get_service_pool(svc_id)
            .map_or(0, |pool| pool.eligible_replica_count());
        let (lock, cv) = &*refresh_events_cb;
        lock.lock().unwrap().push((svc_id.to_owned(), ready_count));
        cv.notify_all();
    }));

    // Gate 0: Service A is cold at version 1.
    let resolved_a = dir
        .resolve_hostname("alpha.apps.rvisor.local")
        .expect("initial cold lookup for alpha");
    assert_eq!(dir.directory_version(), 1);
    assert_eq!(resolved_a.pool.eligible_replica_count(), 0);

    // Gate 1: Post wake (202, version 1), inline refresh records `refreshed_at = Some(1)`,
    // and wait until the watcher's first version long-poll parks at the mock.
    wakeup
        .ensure_replica(
            "svc-alpha",
            WakeDemand {
                queued: 1,
                wait: Duration::from_secs(10),
            },
        )
        .expect("wake for svc-alpha must succeed");
    let first_after = polls.wait_for_poll(0, Duration::from_secs(5));
    assert_eq!(first_after, 1, "first version poll must use after=1");

    // Gate 2: While poll #0 is still parked, make A's replica ready and bump mock version to 2
    // without answering poll #0, then resolve unrelated hostname B so the process observes v2.
    a_ready.store(true, Ordering::Release);
    mock_version.store(2, Ordering::Release);
    let _ = dir
        .resolve_hostname("beta.apps.rvisor.local")
        .expect("unrelated lookup for beta at version 2");
    assert_eq!(
        dir.directory_version(),
        2,
        "unrelated lookup B must raise process-wide observed directory_version to 2"
    );
    assert_eq!(
        resolved_a.pool.eligible_replica_count(),
        0,
        "svc-alpha pool must still be empty before watcher refreshes it"
    );

    // Gate 3: Let parked poll #0 answer as a timeout (version 1) and wait for poll #1 to park.
    polls.answer_poll(0, 1);
    let second_after = polls.wait_for_poll(1, Duration::from_secs(5));
    assert_eq!(
        second_after, 1,
        "next version poll must still use svc-alpha's per-service refreshed_at (1), not process-wide 2"
    );

    // Gate 4: Answer poll #1 with version 2 and wait on the callback gate for svc-alpha's refresh.
    polls.answer_poll(1, 2);
    let (lock, cv) = &*refresh_events;
    let cb_deadline = Instant::now() + Duration::from_secs(5);
    let mut events = lock.lock().unwrap();
    while !events
        .iter()
        .any(|(svc, ready)| svc == "svc-alpha" && *ready > 0)
    {
        let rem = cb_deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_else(|| {
                panic!(
                    "timed out waiting for refresh callback for svc-alpha with ready replica; events={events:?}"
                )
            });
        let (next, _) = cv.wait_timeout(events, rem).unwrap();
        events = next;
    }
    drop(events);

    assert_eq!(resolved_a.pool.eligible_replica_count(), 1);
    assert_eq!(
        resolved_a.pool.eligible_replicas(),
        vec![(JobId::new(1, 10), backend_a_addr)]
    );
    assert!(!wakeup.watcher().is_watching("svc-alpha"));
    assert_eq!(wakeup.watcher().watched_count(), 0);
}

#[test]
fn scale_from_zero_stale_cache_already_ready_replica_reconciles_inline_without_version_poll() {
    let backend = MockProxyV2Backend::start("STALE_CACHE_OK");
    let backend_addr = backend.addr;

    let mock_version = Arc::new(AtomicU64::new(10));
    let ready = Arc::new(AtomicBool::new(false));
    let stale_lookups = Arc::new(AtomicUsize::new(0));
    let version_calls = Arc::new(AtomicUsize::new(0));

    let mock_version_bg = Arc::clone(&mock_version);
    let ready_bg = Arc::clone(&ready);
    let stale_lookups_bg = Arc::clone(&stale_lookups);
    let version_calls_bg = Arc::clone(&version_calls);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                let ver = mock_version_bg.load(Ordering::Acquire);
                match host.as_str() {
                    "stale.apps.rvisor.local" => {
                        stale_lookups_bg.fetch_add(1, Ordering::AcqRel);
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json(
                                "stale.apps.rvisor.local",
                                "svc-stale",
                                ver,
                                ready_bg.load(Ordering::Acquire).then_some(backend_addr),
                            ),
                        )
                    }
                    "other.apps.rvisor.local" => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json("other.apps.rvisor.local", "svc-other", ver, None),
                    ),
                    _ => MockHttpResponse::json(
                        404,
                        "Not Found",
                        format!(r#"{{"error":"not_found","directory_version":{ver}}}"#),
                    ),
                }
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                let ver = mock_version_bg.load(Ordering::Acquire);
                MockHttpResponse::json(202, "Accepted", format!(r#"{{"directory_version":{ver}}}"#))
            }
            ("GET", "/v1/internal/ingress/version") => {
                version_calls_bg.fetch_add(1, Ordering::AcqRel);
                let ver = mock_version_bg.load(Ordering::Acquire);
                MockHttpResponse::json(200, "OK", format!(r#"{{"directory_version":{ver}}}"#))
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    // Seed the edge's cache with an old cold lookup for `svc-stale` at version 10.
    let stale_res = dir
        .resolve_hostname("stale.apps.rvisor.local")
        .expect("initial cold lookup for stale service");
    assert_eq!(dir.directory_version(), 10);
    assert_eq!(stale_res.pool.eligible_replica_count(), 0);

    // `svc-stale`'s replica is already listed by the API at version 11, and an unrelated
    // lookup advances the process-wide `directory_version` to 11 while `svc-stale`'s cached
    // copy stays stale (0 replicas).
    ready.store(true, Ordering::Release);
    mock_version.store(11, Ordering::Release);
    let _ = dir
        .resolve_hostname("other.apps.rvisor.local")
        .expect("unrelated lookup advances process-wide directory_version to 11");
    assert_eq!(dir.directory_version(), 11);
    assert_eq!(stale_res.pool.eligible_replica_count(), 0);

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start proxy");
    let proxy_addr = proxy.local_addr();

    // Wake posts 202 (version 11 == process-wide version); the unconditional inline refresh
    // must still find the already-ready replica, leave `svc-stale` unwatched, and issue zero
    // version long-poll requests.
    let reply = send_sni_and_read_reply(proxy_addr, "stale.apps.rvisor.local");
    assert_eq!(reply, b"STALE_CACHE_OK");
    assert_eq!(backend.hits(), 1);
    assert_eq!(stale_lookups.load(Ordering::Acquire), 2);
    assert!(!wakeup.watcher().is_watching("svc-stale"));
    assert_eq!(wakeup.watcher().watched_count(), 0);
    assert_eq!(
        version_calls.load(Ordering::Acquire),
        0,
        "inline refresh for an already-ready replica must not issue any version request"
    );
    assert_eq!(coord.hold_stats(), HoldStats::default());

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}
