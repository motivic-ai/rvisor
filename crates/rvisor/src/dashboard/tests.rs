use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::assets::MISSING_DIST_MESSAGE;
use super::{DashboardConfig, DashboardServer, parse_api_url};

struct TestTempDir {
    path: PathBuf,
}

impl TestTempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        loop {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self { path },
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("failed to create test temp dir `{}`: {e}", path.display()),
            }
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct RawHttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn send_raw_http(addr: SocketAddr, request: &str) -> RawHttpResponse {
    let mut stream = TcpStream::connect(addr).expect("connect to dashboard server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");
    stream
        .write_all(request.as_bytes())
        .expect("write raw HTTP request");
    stream.flush().expect("flush raw HTTP request");

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .expect("read raw HTTP response");

    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response header/body separator");
    let head = std::str::from_utf8(&raw[..sep]).expect("UTF-8 headers");
    let body = raw[sep + 4..].to_vec();

    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status code");

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    RawHttpResponse {
        status,
        headers,
        body,
    }
}

struct StubUpstream {
    addr: SocketAddr,
    handle: Option<JoinHandle<()>>,
}

impl StubUpstream {
    fn spawn_once<F>(handler: F) -> Self
    where
        F: FnOnce(TcpStream, String) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub upstream");
        let addr = listener.local_addr().expect("stub upstream addr");
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept upstream conn");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                }
            }
            let req_text = String::from_utf8_lossy(&buf).into_owned();
            handler(stream, req_text);
        });
        Self {
            addr,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for StubUpstream {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn make_dist_dir() -> TestTempDir {
    let dir = TestTempDir::new("rvisor-dash-dist");
    fs::write(
        dir.path().join("index.html"),
        b"<!doctype html><h1>dash</h1>",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("assets")).unwrap();
    fs::write(dir.path().join("assets/app.js"), b"console.log('rvisor');").unwrap();
    fs::write(dir.path().join("assets/style.css"), b"body{margin:0}").unwrap();
    fs::write(dir.path().join(".env"), b"SECRET=1").unwrap();
    fs::write(dir.path().join("package.json"), b"{}").unwrap();
    fs::write(dir.path().join("notes.bak"), b"nope").unwrap();
    dir
}

#[test]
fn config_debug_redacts_api_key() {
    let mut cfg = DashboardConfig::new("http://127.0.0.1:8080");
    cfg.api_key = Some("super-secret-bearer-token-999".to_owned());
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("super-secret-bearer-token-999"));
    assert!(dbg.contains("<redacted>"));
}

#[test]
fn parse_api_url_validates_schemes_and_hosts() {
    let parsed = parse_api_url("http://127.0.0.1:8080/api/").unwrap();
    assert_eq!(parsed.host, "127.0.0.1");
    assert_eq!(parsed.port, 8080);
    assert_eq!(parsed.host_header, "127.0.0.1:8080");
    assert_eq!(parsed.base_path, "/api");

    let v6 = parse_api_url("http://[::1]:9090").unwrap();
    assert_eq!(v6.host, "::1");
    assert_eq!(v6.port, 9090);
    assert_eq!(v6.host_header, "[::1]:9090");

    let err = parse_api_url("https://api.example.com").unwrap_err();
    assert!(err.contains("https:// URLs are not supported"));
    assert!(parse_api_url("").is_err());
    assert!(parse_api_url("http://").is_err());
    assert!(parse_api_url("http://127.0.0.1:0").is_err());
    assert!(parse_api_url("ftp://127.0.0.1").is_err());
}

#[test]
fn static_serving_assets_spa_fallback_and_security_filters() {
    let dist = make_dist_dir();
    let outside = TestTempDir::new("rvisor-dash-outside");
    let outside_file = outside.path().join("secret.txt");
    fs::write(&outside_file, b"top-secret").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside_file, dist.path().join("escape.txt")).unwrap();
    }

    let mut cfg = DashboardConfig::new("http://127.0.0.1:1");
    cfg.dist_dir = dist.path().to_path_buf();
    let server = DashboardServer::start(cfg).unwrap();

    // Root serves index.html
    let root = send_raw_http(server.addr(), "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(root.status, 200);
    assert_eq!(
        root.headers.get("content-type").map(String::as_str),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        root.headers
            .get("x-content-type-options")
            .map(String::as_str),
        Some("nosniff")
    );
    assert_eq!(root.body, b"<!doctype html><h1>dash</h1>");

    // JS and CSS assets
    let js = send_raw_http(
        server.addr(),
        "GET /assets/app.js HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(js.status, 200);
    assert_eq!(
        js.headers.get("content-type").map(String::as_str),
        Some("application/javascript; charset=utf-8")
    );
    assert_eq!(js.body, b"console.log('rvisor');");

    let css = send_raw_http(
        server.addr(),
        "GET /assets/style.css HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(css.status, 200);
    assert_eq!(
        css.headers.get("content-type").map(String::as_str),
        Some("text/css; charset=utf-8")
    );

    // SPA navigation fallback with Accept: text/html
    let nav = send_raw_http(
        server.addr(),
        "GET /sandboxes/job-123 HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\nSec-Fetch-Mode: navigate\r\n\r\n",
    );
    assert_eq!(nav.status, 200);
    assert_eq!(nav.body, b"<!doctype html><h1>dash</h1>");

    // Non-navigate Sec-Fetch-Mode -> 404
    let cors = send_raw_http(
        server.addr(),
        "GET /sandboxes/job-123 HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\nSec-Fetch-Mode: cors\r\n\r\n",
    );
    assert_eq!(cors.status, 404);

    // assets/foo never falls back to index.html -> 404
    let asset_miss = send_raw_http(
        server.addr(),
        "GET /assets/foo HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\n\r\n",
    );
    assert_eq!(asset_miss.status, 404);

    // missing.js has dot in leaf -> 404
    let js_miss = send_raw_http(
        server.addr(),
        "GET /missing.js HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\n\r\n",
    );
    assert_eq!(js_miss.status, 404);

    // Dotfile -> 404
    let dotfile = send_raw_http(
        server.addr(),
        "GET /.env HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(dotfile.status, 404);

    // Disallowed filename -> 404
    let pkg = send_raw_http(
        server.addr(),
        "GET /package.json HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(pkg.status, 404);

    // Unknown extension -> 404
    let bak = send_raw_http(
        server.addr(),
        "GET /notes.bak HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(bak.status, 404);

    // Symlink escape outside dist -> 403
    #[cfg(unix)]
    {
        let sym = send_raw_http(
            server.addr(),
            "GET /escape.txt HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(sym.status, 403);
    }
}

#[test]
fn missing_dist_returns_503() {
    let base = TestTempDir::new("rvisor-dash-missing");
    let mut cfg = DashboardConfig::new("http://127.0.0.1:1");
    cfg.dist_dir = base.path().join("does-not-exist");
    let server = DashboardServer::start(cfg).unwrap();

    let resp = send_raw_http(server.addr(), "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(resp.status, 503);
    assert_eq!(resp.body, MISSING_DIST_MESSAGE);
}

#[test]
fn read_only_methods_and_path_validation() {
    let dist = make_dist_dir();
    let mut cfg = DashboardConfig::new("http://127.0.0.1:1");
    cfg.dist_dir = dist.path().to_path_buf();
    let server = DashboardServer::start(cfg).unwrap();

    for method in ["POST", "DELETE", "PUT"] {
        let resp = send_raw_http(
            server.addr(),
            &format!("{method} /v1/frontend/sandboxes HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        );
        assert_eq!(resp.status, 405, "method {method}");
        assert_eq!(
            resp.headers.get("allow").map(String::as_str),
            Some("GET, HEAD")
        );
        assert_eq!(
            resp.headers.get("cache-control").map(String::as_str),
            Some("no-store")
        );
    }

    for bad_path in [
        "/v1/../secret",
        "/v1/a%2fb",
        "/v1/a%2Fb",
        "/v1/a%5cb",
        "/v1/a\\b",
        "/v1/bad%00null",
        "/v1/bad%0d%0a",
    ] {
        let resp = send_raw_http(
            server.addr(),
            &format!("GET {bad_path} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        );
        assert_eq!(resp.status, 400, "bad path {bad_path}");
    }
}

#[test]
fn proxy_get_and_head_forward_auth_and_redact_key() {
    let secret = "rk_live_secret_token_xyz";
    let captured = Arc::new(Mutex::new(String::new()));
    let cap_clone = Arc::clone(&captured);

    let upstream = StubUpstream::spawn_once(move |mut stream, req_text| {
        *cap_clone.lock().unwrap() = req_text;
        let body = format!(r#"{{"items":[],"echo":"{secret}"}}"#);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let mut cfg = DashboardConfig::new(upstream.url());
    cfg.api_key = Some(secret.to_owned());
    let server = DashboardServer::start(cfg).unwrap();

    let resp = send_raw_http(
        server.addr(),
        "GET /v1/frontend/sandboxes?limit=10 HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(resp.status, 200);
    assert_eq!(
        resp.headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    let body_str = String::from_utf8(resp.body).unwrap();
    assert!(!body_str.contains(secret));
    assert!(body_str.contains("[redacted]"));

    let upstream_req = captured.lock().unwrap().clone();
    assert!(upstream_req.starts_with("GET /v1/frontend/sandboxes?limit=10 HTTP/1.1\r\n"));
    assert!(upstream_req.contains(&format!("Authorization: Bearer {secret}\r\n")));

    // HEAD request
    let head_cap = Arc::new(Mutex::new(String::new()));
    let head_cap_clone = Arc::clone(&head_cap);
    let head_upstream = StubUpstream::spawn_once(move |mut stream, req_text| {
        *head_cap_clone.lock().unwrap() = req_text;
        let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 42\r\nConnection: close\r\n\r\n";
        stream.write_all(resp.as_bytes()).unwrap();
    });
    let mut head_cfg = DashboardConfig::new(head_upstream.url());
    head_cfg.api_key = Some(secret.to_owned());
    let head_server = DashboardServer::start(head_cfg).unwrap();

    let head_resp = send_raw_http(
        head_server.addr(),
        "HEAD /v1/frontend/sandboxes?limit=10 HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(head_resp.status, 200);
    assert!(head_resp.body.is_empty());
    assert!(
        head_cap
            .lock()
            .unwrap()
            .starts_with("HEAD /v1/frontend/sandboxes?limit=10 HTTP/1.1\r\n")
    );
}

#[test]
fn proxy_chunked_response_decoded_and_bounded() {
    let upstream = StubUpstream::spawn_once(|mut stream, _| {
        let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n7\r\n{\"ok\": \r\n5\r\ntrue}\r\n0\r\n\r\n";
        stream.write_all(resp.as_bytes()).unwrap();
    });
    let cfg = DashboardConfig::new(upstream.url());
    let server = DashboardServer::start(cfg).unwrap();

    let resp = send_raw_http(
        server.addr(),
        "GET /v1/frontend/workers HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, br#"{"ok": true}"#);

    // Oversized chunked response -> 502 upstream_too_large
    let big_upstream = StubUpstream::spawn_once(|mut stream, _| {
        let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n10\r\n0123456789abcdef\r\n0\r\n\r\n";
        let _ = stream.write_all(resp.as_bytes());
    });
    let mut big_cfg = DashboardConfig::new(big_upstream.url());
    big_cfg.max_upstream_bytes = 8;
    let big_server = DashboardServer::start(big_cfg).unwrap();

    let big_resp = send_raw_http(
        big_server.addr(),
        "GET /v1/frontend/workers HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(big_resp.status, 502);
    assert_eq!(big_resp.body, br#"{"error":"upstream_too_large"}"#);
}

#[test]
fn proxy_rejects_redirect_oversized_content_length_timeout_and_refused() {
    // 302 redirect -> 502 upstream_redirect
    let redir_upstream = StubUpstream::spawn_once(|mut stream, _| {
        let resp = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        stream.write_all(resp.as_bytes()).unwrap();
    });
    let redir_server = DashboardServer::start(DashboardConfig::new(redir_upstream.url())).unwrap();
    let redir_resp = send_raw_http(
        redir_server.addr(),
        "GET /v1/frontend/sandboxes HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(redir_resp.status, 502);
    assert_eq!(redir_resp.body, br#"{"error":"upstream_redirect"}"#);

    // Content-Length > max_upstream_bytes -> 502 upstream_too_large
    let cl_upstream = StubUpstream::spawn_once(|mut stream, _| {
        let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(resp.as_bytes());
    });
    let mut cl_cfg = DashboardConfig::new(cl_upstream.url());
    cl_cfg.max_upstream_bytes = 16;
    let cl_server = DashboardServer::start(cl_cfg).unwrap();
    let cl_resp = send_raw_http(
        cl_server.addr(),
        "GET /v1/frontend/sandboxes HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(cl_resp.status, 502);
    assert_eq!(cl_resp.body, br#"{"error":"upstream_too_large"}"#);

    // Slow stall -> 504 upstream_timeout
    let stall_upstream = StubUpstream::spawn_once(|_stream, _| {
        thread::sleep(Duration::from_millis(500));
    });
    let mut stall_cfg = DashboardConfig::new(stall_upstream.url());
    stall_cfg.upstream_deadline = Duration::from_millis(120);
    let stall_server = DashboardServer::start(stall_cfg).unwrap();
    let stall_resp = send_raw_http(
        stall_server.addr(),
        "GET /v1/frontend/sandboxes HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(stall_resp.status, 504);
    assert_eq!(stall_resp.body, br#"{"error":"upstream_timeout"}"#);

    // Connection refused -> 502 bad_gateway
    let closed_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);
    let refused_server =
        DashboardServer::start(DashboardConfig::new(format!("http://{closed_addr}"))).unwrap();
    let refused_resp = send_raw_http(
        refused_server.addr(),
        "GET /v1/frontend/sandboxes HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(refused_resp.status, 502);
    assert_eq!(
        refused_resp.body,
        br#"{"error":"bad_gateway","message":"upstream API request failed"}"#
    );
}
