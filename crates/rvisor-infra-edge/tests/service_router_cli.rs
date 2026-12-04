#![forbid(unsafe_code)]

//! CLI tests for the standalone `rvisor-infra-edge service-router` binary:
//! - fail-closed auth defaults (`--public`, `--bearer-token`, `--api`),
//! - flag validation (contradictory flags, `--cold-start-timeout-ms` ceiling, `--backend`
//!   refused with `--api-host-check`),
//! - directory-owned membership with `--api ADDR --api-host-check` and zero `--backend`:
//!   warm first request without wake, live member swap at higher version, member removal,
//!   and `--scale-from-zero` cold start followed by removal.
//!
//! Every child and background thread is reaped by an RAII guard; every listener binds `127.0.0.1:0`.

#[path = "support/router_process.rs"]
mod router_process;
mod support;
use router_process::{
    ChildGuard, assert_key_absent, command_output, mentions_flag, router_command,
};

use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use support::{DEFAULT_DIRECTORY_EPOCH, MockApiServer, MockHttpResponse};

struct JoinGuard<T>(Option<JoinHandle<T>>);

impl<T> JoinGuard<T> {
    fn join(&mut self) -> T {
        self.0
            .take()
            .expect("join guard already joined")
            .join()
            .expect("helper thread panicked")
    }
}

impl<T> Drop for JoinGuard<T> {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            let _ = h.join();
        }
    }
}

struct RouterChild {
    child: ChildGuard,
    _reserved_ports: Vec<DeadPort>,
    _logs: support::temp_dir::TempDir,
}

/// A loopback TCP port reserved for the lifetime of this guard without calling `listen()`, so
/// no concurrent test can reuse the port while every connect gets an immediate `ECONNREFUSED`.
struct DeadPort(tokio::net::TcpSocket);

impl DeadPort {
    fn reserve() -> Self {
        let sock = tokio::net::TcpSocket::new_v4().expect("create dead-port socket");
        sock.bind("127.0.0.1:0".parse().unwrap())
            .expect("bind dead-port socket");
        Self(sock)
    }

    fn addr(&self) -> SocketAddr {
        self.0.local_addr().expect("dead-port local_addr")
    }
}

fn base_args_no_backend() -> Vec<String> {
    [
        "service-router",
        "--listen",
        "127.0.0.1:0",
        "--service-id",
        "cli",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

fn base_args(backend: SocketAddr) -> Vec<String> {
    let mut args = base_args_no_backend();
    args.push("--backend".to_owned());
    args.push(backend.to_string());
    args
}

fn spawn_router_with_args(args: &[String]) -> (RouterChild, SocketAddr, String) {
    spawn_router_with_stderr(args, None)
}

fn spawn_router_with_stderr(
    args: &[String],
    stderr: Option<Stdio>,
) -> (RouterChild, SocketAddr, String) {
    let tmp = support::temp_dir::TempDir::new();
    let log = tmp.0.join("router.log");
    let file = File::create(&log).unwrap();
    let mut child = RouterChild {
        child: ChildGuard(
            router_command()
                .args(args)
                .stdin(Stdio::null())
                .stderr(stderr.unwrap_or_else(|| file.try_clone().unwrap().into()))
                .stdout(file)
                .spawn()
                .expect("spawn service-router"),
        ),
        _reserved_ports: Vec::new(),
        _logs: tmp,
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let line = loop {
        let output = fs::read_to_string(&log).unwrap();
        if let Some(line) = output
            .split_inclusive('\n')
            .find(|line| line.ends_with('\n') && line.contains("service-router ready "))
        {
            break line.to_owned();
        }
        assert!(
            child.child.0.try_wait().unwrap().is_none(),
            "service-router exited before ready: {output}"
        );
        assert!(
            Instant::now() < deadline,
            "timed out waiting for service-router ready: {output}"
        );
        thread::sleep(Duration::from_millis(5));
    };
    let addr = line
        .split_whitespace()
        .find_map(|w| w.strip_prefix("listen="))
        .unwrap_or_else(|| panic!("no listen= in {line:?}"))
        .parse()
        .unwrap();
    (child, addr, line)
}

fn spawn_router(extra: &[&str]) -> (RouterChild, SocketAddr) {
    let dead = DeadPort::reserve();
    let mut args = base_args(dead.addr());
    args.extend(extra.iter().map(|s| s.to_string()));
    let (mut child, addr, ready) = spawn_router_with_args(&args);
    child._reserved_ports.push(dead);
    assert!(
        ready.contains("backends=1"),
        "static router ready line must report backends=1, got: {ready:?}"
    );
    (child, addr)
}

fn http_get(router: SocketAddr, host: &str, authorization: Option<&str>) -> (u16, String) {
    let mut s = TcpStream::connect_timeout(&router, Duration::from_secs(5)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut req = format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    if let Some(a) = authorization {
        req.push_str(&format!("Authorization: {a}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let code = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("bad response: {text:?}"));
    (code, body.to_owned())
}

fn status(router: SocketAddr, authorization: Option<&str>) -> u16 {
    http_get(router, "cli.local", authorization).0
}

fn wait_until(limit: Duration, what: &str, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < limit, "{what}: timed out after {limit:?}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Minimal HTTP/1.1 backend on `127.0.0.1:0` counting every accepted TCP connection.
struct CountingBackend {
    addr: SocketAddr,
    accepted: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    conn_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl CountingBackend {
    fn start(tag: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind counting backend");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let accepted = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let conn_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        let accepted_bg = Arc::clone(&accepted);
        let stop_bg = Arc::clone(&stop);
        let conns_bg = Arc::clone(&conn_threads);

        let accept_thread = thread::Builder::new()
            .name(format!("test-backend-{tag}"))
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            if stop_bg.load(Ordering::Acquire) {
                                let _ = stream.shutdown(Shutdown::Both);
                                break;
                            }
                            accepted_bg.fetch_add(1, Ordering::AcqRel);
                            let jh = thread::spawn(move || {
                                let _ = stream.set_nodelay(true);
                                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                                let mut buf = Vec::with_capacity(1024);
                                let mut chunk = [0u8; 512];
                                while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16384
                                {
                                    match stream.read(&mut chunk) {
                                        Ok(0) => break,
                                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                                            continue;
                                        }
                                        Err(_) => break,
                                    }
                                }
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{tag}",
                                    tag.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                                let _ = stream.flush();
                                let _ = stream.shutdown(Shutdown::Both);
                            });
                            let mut conns = conns_bg.lock().unwrap();
                            conns.retain(|h| !h.is_finished());
                            conns.push(jh);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => break,
                    }
                }
            })
            .expect("spawn counting backend");

        Self {
            addr,
            accepted,
            stop,
            accept_thread: Some(accept_thread),
            conn_threads,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::Acquire)
    }
}

impl Drop for CountingBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        let handles = std::mem::take(&mut *self.conn_threads.lock().unwrap());
        for h in handles {
            let _ = h.join();
        }
    }
}

struct DirSnapshot {
    version: u64,
    scale_from_zero: bool,
    hold_timeout_ms: Option<u64>,
    replicas: Vec<(&'static str, SocketAddr, &'static str)>,
    stopped: bool,
}

struct MockDirectoryState {
    service_id: &'static str,
    tenant_id: u64,
    host: &'static str,
    snap: Mutex<DirSnapshot>,
    cv: Condvar,
    auth_polls: AtomicUsize,
    lookup_count: AtomicUsize,
    wake_count: AtomicUsize,
    fail_wakeups: AtomicBool,
    version_poll_count: AtomicUsize,
}

struct MockDirectoryApi {
    state: Arc<MockDirectoryState>,
    server: Option<MockApiServer>,
}

impl MockDirectoryApi {
    fn start(
        service_id: &'static str,
        tenant_id: u64,
        host: &'static str,
        initial: DirSnapshot,
    ) -> Self {
        let state = Arc::new(MockDirectoryState {
            service_id,
            tenant_id,
            host,
            snap: Mutex::new(initial),
            cv: Condvar::new(),
            auth_polls: AtomicUsize::new(0),
            lookup_count: AtomicUsize::new(0),
            wake_count: AtomicUsize::new(0),
            fail_wakeups: AtomicBool::new(false),
            version_poll_count: AtomicUsize::new(0),
        });
        let st = Arc::clone(&state);
        let server = MockApiServer::start(Arc::new(move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/internal/v1/ingress/service-auth") => {
                    st.auth_polls.fetch_add(1, Ordering::AcqRel);
                    let ver = st.snap.lock().unwrap().version;
                    MockHttpResponse::json(
                        200,
                        "OK",
                        format!(
                            r#"{{"auth_mode":"public","auth_required":false,"directory_epoch":"{DEFAULT_DIRECTORY_EPOCH}","directory_version":{ver},"max_age_ms":60000,"service_id":"{}","tenant_id":{},"token_hash":"rvisor-service-token-v1","token_version":1,"tokens":[]}}"#,
                            st.service_id, st.tenant_id
                        ),
                    )
                }
                ("GET", "/internal/v1/ingress/lookup") => {
                    st.lookup_count.fetch_add(1, Ordering::AcqRel);
                    let requested = req.query_param("host").unwrap_or_default();
                    let guard = st.snap.lock().unwrap();
                    if requested != st.host {
                        return MockHttpResponse::api_error(
                            404,
                            "Not Found",
                            "not_found",
                            DEFAULT_DIRECTORY_EPOCH,
                            guard.version,
                        );
                    }
                    let reps: Vec<String> = guard
                        .replicas
                        .iter()
                        .map(|(jid, ep, state)| {
                            format!(r#"{{"job_id":"{jid}","endpoint":"{ep}","state":"{state}"}}"#)
                        })
                        .collect();
                    let hold_field = match guard.hold_timeout_ms {
                        Some(ms) => format!(r#","hold_timeout_ms":{ms}"#),
                        None => String::new(),
                    };
                    let body = format!(
                        r#"{{
                        "routable": true,
                        "hostname": "{}",
                        "directory_epoch": "{DEFAULT_DIRECTORY_EPOCH}",
                        "directory_version": {},
                        "tenant_id": {},
                        "domain_kind": "platform_wildcard",
                        "exposure_mode": "shared_proxy",
                        "cert_id": null,
                        "cert_tenant_id": null,
                        "ownership_state": "platform_wildcard",
                        "target": {{
                            "kind": "replica_pool",
                            "service_id": "{}",
                            "tenant_id": {},
                            "balancing_policy": "round_robin",
                            "scale_from_zero": {},
                            "drain_timeout_ms": 5000{}
                            ,"replicas": [{}]
                        }}
                    }}"#,
                        st.host,
                        guard.version,
                        st.tenant_id,
                        st.service_id,
                        st.tenant_id,
                        guard.scale_from_zero,
                        hold_field,
                        reps.join(",")
                    );
                    MockHttpResponse::json(200, "OK", body)
                }
                ("POST", "/internal/v1/ingress/wakeup") => {
                    st.wake_count.fetch_add(1, Ordering::AcqRel);
                    if st.fail_wakeups.load(Ordering::Acquire) {
                        return MockHttpResponse::json(500, "Internal Server Error", "{}");
                    }
                    let ver = st.snap.lock().unwrap().version;
                    MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, ver)
                }
                ("GET", "/internal/v1/ingress/version") => {
                    st.version_poll_count.fetch_add(1, Ordering::AcqRel);
                    let after = req
                        .query_param("after")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    let timeout_ms = req
                        .query_param("timeout_ms")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(1_000)
                        .min(5_000);
                    let req_epoch = req.query_param("epoch");
                    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                    let mut guard = st.snap.lock().unwrap();
                    while !guard.stopped
                        && guard.version <= after
                        && req_epoch
                            .as_deref()
                            .is_none_or(|e| e == DEFAULT_DIRECTORY_EPOCH)
                    {
                        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                            break;
                        };
                        if left.is_zero() {
                            break;
                        }
                        let (g, _) = st.cv.wait_timeout(guard, left).unwrap();
                        guard = g;
                    }
                    let ver = guard.version;
                    MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, ver)
                }
                _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
            }
        }));
        Self {
            state,
            server: Some(server),
        }
    }

    fn addr(&self) -> SocketAddr {
        self.server.as_ref().unwrap().addr()
    }

    fn update(&self, f: impl FnOnce(&mut DirSnapshot)) {
        let mut guard = self.state.snap.lock().unwrap();
        f(&mut guard);
        self.state.cv.notify_all();
    }

    fn wait_auth_ready(&self) {
        // Two polls guarantees the first snapshot was parsed and installed in HashedServiceAuth.
        wait_until(
            Duration::from_secs(5),
            "service-auth feed to ingest initial snapshot",
            || self.state.auth_polls.load(Ordering::Acquire) >= 2,
        );
    }
}

impl Drop for MockDirectoryApi {
    fn drop(&mut self) {
        {
            let mut guard = self.state.snap.lock().unwrap();
            guard.stopped = true;
            self.state.cv.notify_all();
        }
        drop(self.server.take());
    }
}

#[test]
fn cli_router_denies_by_default_and_opens_only_on_explicit_public() {
    let (_g, at) = spawn_router(&[]);
    assert_eq!(status(at, None), 401, "no auth flags must deny");
    assert_eq!(status(at, Some("Bearer anything")), 401);

    let tmp = support::temp_dir::TempDir::new();
    let bearer_file = tmp.0.join("bearer.token");
    fs::write(&bearer_file, "cli-secret").unwrap();
    let (_g, at) = spawn_router(&["--bearer-token-file", bearer_file.to_str().unwrap()]);
    assert_eq!(status(at, None), 401);
    assert_eq!(status(at, Some("Bearer cli-secret")), 502, "past the gate");

    let (_g, at) = spawn_router(&["--public"]);
    assert_eq!(status(at, None), 502, "--public admits a tokenless request");

    // `--api` with nothing listening: no snapshot ever lands, so everything is denied.
    let dead_api = DeadPort::reserve();
    let api = dead_api.addr().to_string();
    let (_g, at) = spawn_router(&["--api", &api, "--tenant-id", "7"]);
    assert_eq!(status(at, None), 401);
    assert_eq!(status(at, Some("Bearer rvst_00.11")), 401);
}

#[test]
fn cli_router_refuses_contradictory_auth_flags() {
    let tmp = support::temp_dir::TempDir::new();
    let tok_file = tmp.0.join("tok");
    fs::write(&tok_file, "x").unwrap();
    let tok_path = tok_file.to_str().unwrap();
    let dead_api = DeadPort::reserve();
    let api = dead_api.addr().to_string();
    for (with_backend, extra) in [
        (true, vec!["--public", "--bearer-token-file", tok_path]),
        (true, vec!["--bearer-token-file", tok_path, "--public"]),
        (true, vec!["--api", api.as_str(), "--public"]),
        (
            true,
            vec!["--api", api.as_str(), "--bearer-token-file", tok_path],
        ),
        (false, vec!["--api-host-check"]),
        (false, vec!["--scale-from-zero"]),
        (true, vec!["--tls-remote-signer"]),
        (true, vec!["--api", api.as_str(), "--tls-remote-signer"]),
        (
            true,
            vec!["--tls-cert", "demo.apps.rvisor.local=1:/nonexistent.pem"],
        ),
        (
            true,
            vec![
                "--api",
                api.as_str(),
                "--router-token-file",
                tok_path,
                "--api-token-file",
                tok_path,
            ],
        ),
        (
            true,
            vec![
                "--api",
                api.as_str(),
                "--api-key-file",
                tok_path,
                "--api-token-file",
                tok_path,
            ],
        ),
    ] {
        let _dead_backend;
        let mut args = if with_backend {
            _dead_backend = Some(DeadPort::reserve());
            base_args(_dead_backend.as_ref().unwrap().addr())
        } else {
            _dead_backend = None;
            base_args_no_backend()
        };
        args.extend(extra.iter().map(|s| s.to_string()));
        let out = command_output(router_command().args(&args), Duration::from_secs(10)).unwrap();
        assert!(!out.status.success(), "{extra:?} must refuse to start");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(!stdout.contains("ready"), "{extra:?} started: {stdout}");
    }
}

#[test]
fn cli_router_refuses_backend_with_api_host_check() {
    let dead_api = DeadPort::reserve();
    let dead_backend = DeadPort::reserve();
    let api = dead_api.addr().to_string();
    let mut args = base_args(dead_backend.addr());
    args.extend(
        ["--api", api.as_str(), "--api-host-check"]
            .into_iter()
            .map(str::to_owned),
    );
    let out = command_output(router_command().args(&args), Duration::from_secs(10)).unwrap();
    assert!(
        !out.status.success(),
        "--backend with --api-host-check must refuse to start"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stdout.contains("ready"), "unexpected ready: {stdout}");
    assert!(
        mentions_flag(&stderr, "--backend") && mentions_flag(&stderr, "--api-host-check"),
        "stderr must name --backend and --api-host-check, got: {stderr}"
    );
}

#[test]
fn cli_router_refuses_cold_start_timeout_above_ceiling() {
    let dead_api = DeadPort::reserve();
    let api = dead_api.addr().to_string();

    // Without --scale-from-zero (no periodic load reporter), the ceiling stays 60000 ms.
    for (with_backend, extra, expected_limit) in [
        (
            true,
            vec!["--public", "--cold-start-timeout-ms", "60001"],
            "60000",
        ),
        (
            false,
            vec![
                "--api",
                api.as_str(),
                "--api-host-check",
                "--cold-start-timeout-ms",
                "120000",
            ],
            "60000",
        ),
        (
            true,
            vec!["--public", "--cold-start-timeout-ms", "0"],
            "60000",
        ),
        // With --scale-from-zero (periodic load reporter running), the ceiling is 600000 ms.
        (
            false,
            vec![
                "--api",
                api.as_str(),
                "--api-host-check",
                "--scale-from-zero",
                "--cold-start-timeout-ms",
                "600001",
            ],
            "600000",
        ),
        (
            false,
            vec![
                "--api",
                api.as_str(),
                "--api-host-check",
                "--scale-from-zero",
                "--cold-start-timeout-ms",
                "0",
            ],
            "600000",
        ),
    ] {
        let _dead_backend;
        let mut args = if with_backend {
            _dead_backend = Some(DeadPort::reserve());
            base_args(_dead_backend.as_ref().unwrap().addr())
        } else {
            _dead_backend = None;
            base_args_no_backend()
        };
        args.extend(extra.iter().map(|s| s.to_string()));
        let out = command_output(router_command().args(&args), Duration::from_secs(10)).unwrap();
        assert!(!out.status.success(), "{extra:?} must refuse to start");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stdout.contains("ready"), "{extra:?} started: {stdout}");
        assert!(
            stderr.contains(expected_limit),
            "{extra:?} error should name the {expected_limit} ms limit, got stderr: {stderr}"
        );
    }

    // Without --scale-from-zero, at the 60000 ms ceiling startup succeeds cleanly.
    let (_g, at) = spawn_router(&["--public", "--cold-start-timeout-ms", "60000"]);
    assert_eq!(status(at, None), 502);

    // With --scale-from-zero --api-host-check, 120000 ms and 600000 ms are accepted.
    for timeout_ms in ["120000", "600000"] {
        let mut args = base_args_no_backend();
        args.extend(
            [
                "--api",
                api.as_str(),
                "--api-host-check",
                "--scale-from-zero",
                "--cold-start-timeout-ms",
                timeout_ms,
            ]
            .into_iter()
            .map(str::to_owned),
        );
        let (_child, _addr, ready) = spawn_router_with_args(&args);
        assert!(
            ready.contains("members=api"),
            "expected ready router with --cold-start-timeout-ms {timeout_ms}, got: {ready:?}"
        );
    }
}

#[test]
fn cli_router_validates_load_report_ms_range() {
    let dead_api = DeadPort::reserve();
    let api = dead_api.addr().to_string();

    for bad in ["500", "0", "999", "20001", "not-a-number"] {
        let mut args = base_args_no_backend();
        args.extend(
            [
                "--api",
                api.as_str(),
                "--api-host-check",
                "--scale-from-zero",
                "--load-report-ms",
                bad,
            ]
            .into_iter()
            .map(str::to_owned),
        );
        let out = command_output(router_command().args(&args), Duration::from_secs(10)).unwrap();
        assert!(
            !out.status.success(),
            "--load-report-ms {bad} must refuse to start"
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stdout.contains("ready"), "unexpected ready: {stdout}");
        assert!(
            mentions_flag(&stderr, "--load-report-ms") && stderr.contains("1000..=20000"),
            "--load-report-ms {bad} stderr must name flag and its range, got: {stderr}"
        );
    }

    // Both ends of the range start.
    for ok in ["1000", "20000"] {
        let mut ok_args = base_args_no_backend();
        ok_args.extend(
            [
                "--api",
                api.as_str(),
                "--api-host-check",
                "--scale-from-zero",
                "--load-report-ms",
                ok,
            ]
            .into_iter()
            .map(str::to_owned),
        );
        let (_child, _addr, ready) = spawn_router_with_args(&ok_args);
        assert!(
            ready.contains("members=api"),
            "expected ready router with --load-report-ms {ok}, got: {ready:?}"
        );
    }
}

#[test]
fn cli_router_exits_when_ready_line_has_no_reader() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut child = ChildGuard(
        router_command()
            .args(["service-router", "--run-ms", "60000"])
            .stdout(writer)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let status = child
        .wait(Duration::from_secs(5))
        .expect("router kept running after readiness failed");
    let stderr = std::io::read_to_string(child.0.stderr.take().unwrap()).unwrap();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("write service-router ready line"),
        "{stderr}"
    );
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn cli_router_keeps_reporting_after_stderr_closes() {
    // Leave the backend request in flight across successive report periods.
    let backend = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = MockDirectoryApi::start(
        "cli",
        0,
        "cli.local",
        DirSnapshot {
            version: 1,
            scale_from_zero: true,
            hold_timeout_ms: None,
            replicas: vec![(
                "job-000g000000000001",
                backend.local_addr().unwrap(),
                "ready",
            )],
            stopped: false,
        },
    );
    api.state.fail_wakeups.store(true, Ordering::Release);
    let mut args = base_args_no_backend();
    args.extend(
        [
            "--api",
            &api.addr().to_string(),
            "--api-host-check",
            "--scale-from-zero",
            "--load-report-ms",
            "1000",
            "--auth-poll-ms",
            "50",
        ]
        .map(str::to_owned),
    );
    let (mut router, addr, _) = spawn_router_with_stderr(&args, Some(Stdio::piped()));
    drop(router.child.0.stderr.take().unwrap());
    api.wait_auth_ready();
    let mut request = TcpStream::connect(addr).unwrap();
    request
        .write_all(b"GET / HTTP/1.1\r\nHost: cli.local\r\n\r\n")
        .unwrap();
    wait_until(Duration::from_secs(8), "second failed load report", || {
        api.state.wake_count.load(Ordering::Acquire) >= 2
    });
}

#[test]
fn cli_router_scale_from_zero_requires_api_host_check() {
    let dead_api = DeadPort::reserve();
    let api = dead_api.addr().to_string();
    let mut args = base_args_no_backend();
    args.extend(
        ["--api", api.as_str(), "--scale-from-zero"]
            .into_iter()
            .map(str::to_owned),
    );
    let out = command_output(router_command().args(&args), Duration::from_secs(10)).unwrap();
    assert!(
        !out.status.success(),
        "--api --scale-from-zero without --api-host-check must fail"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stdout.contains("ready"), "unexpected ready: {stdout}");
    assert!(
        mentions_flag(&stderr, "--api-host-check"),
        "stderr must name --api-host-check, got: {stderr}"
    );
}

#[test]
fn cli_router_api_host_check_warm_service_routes_first_request_without_wake() {
    let backend = CountingBackend::start("warm-member");
    let api = MockDirectoryApi::start(
        "svc-warm",
        7,
        "warm.apps.rvisor.local",
        DirSnapshot {
            version: 1,
            scale_from_zero: true,
            hold_timeout_ms: None,
            replicas: vec![("job-000g000000000001", backend.addr(), "healthy")],
            stopped: false,
        },
    );

    // Warm start with --scale-from-zero and --known-host (and zero --backend).
    let args_sfz: Vec<String> = [
        "service-router",
        "--listen",
        "127.0.0.1:0",
        "--service-id",
        "svc-warm",
        "--tenant-id",
        "7",
        "--api",
        &api.addr().to_string(),
        "--api-host-check",
        "--scale-from-zero",
        "--known-host",
        "warm.apps.rvisor.local",
        "--auth-poll-ms",
        "50",
        "--host-cache-ttl-ms",
        "200",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let (_router_sfz, addr_sfz, ready_sfz) = spawn_router_with_args(&args_sfz);
    assert!(
        ready_sfz.contains("members=api") && !ready_sfz.contains("backends="),
        "expected members=api in ready line, got: {ready_sfz:?}"
    );
    api.wait_auth_ready();

    let (code, body) = http_get(addr_sfz, "warm.apps.rvisor.local", None);
    assert_eq!(code, 200, "warm first request must succeed, body={body:?}");
    assert_eq!(body, "warm-member");
    assert_eq!(backend.accepted(), 1);
    assert_eq!(
        api.state.wake_count.load(Ordering::Acquire),
        0,
        "warm service must not send any wake request"
    );
    assert!(api.state.lookup_count.load(Ordering::Acquire) >= 1);
}

#[test]
fn cli_router_api_host_check_warm_service_without_scale_from_zero_routes_first_request() {
    let backend = CountingBackend::start("warm-member");
    let api = MockDirectoryApi::start(
        "svc-warm",
        7,
        "warm.apps.rvisor.local",
        DirSnapshot {
            version: 1,
            scale_from_zero: true,
            hold_timeout_ms: None,
            replicas: vec![("job-000g000000000001", backend.addr(), "healthy")],
            stopped: false,
        },
    );

    // Warm start with --scale-from-zero OFF (and zero --backend).
    let args_plain: Vec<String> = [
        "service-router",
        "--listen",
        "127.0.0.1:0",
        "--service-id",
        "svc-warm",
        "--tenant-id",
        "7",
        "--api",
        &api.addr().to_string(),
        "--api-host-check",
        "--auth-poll-ms",
        "50",
        "--host-cache-ttl-ms",
        "200",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let (_router_plain, addr_plain, ready_plain) = spawn_router_with_args(&args_plain);
    assert!(
        ready_plain.contains("members=api") && !ready_plain.contains("backends="),
        "expected members=api in ready line, got: {ready_plain:?}"
    );
    api.wait_auth_ready();

    let (code, body) = http_get(addr_plain, "warm.apps.rvisor.local", None);
    assert_eq!(
        code, 200,
        "warm non-sfz request must succeed, body={body:?}"
    );
    assert_eq!(body, "warm-member");
    assert_eq!(backend.accepted(), 1);
    assert_eq!(api.state.wake_count.load(Ordering::Acquire), 0);
    assert!(api.state.lookup_count.load(Ordering::Acquire) >= 1);
}

#[test]
fn cli_router_api_host_check_follows_directory_swap_and_removal() {
    let backend_a = CountingBackend::start("member-a");
    let backend_b = CountingBackend::start("member-b");
    let api = MockDirectoryApi::start(
        "svc-dir",
        7,
        "dir.apps.rvisor.local",
        DirSnapshot {
            version: 1,
            scale_from_zero: false,
            hold_timeout_ms: None,
            replicas: vec![("job-000g000000000001", backend_a.addr(), "healthy")],
            stopped: false,
        },
    );

    let args: Vec<String> = [
        "service-router",
        "--listen",
        "127.0.0.1:0",
        "--service-id",
        "svc-dir",
        "--tenant-id",
        "7",
        "--api",
        &api.addr().to_string(),
        "--api-host-check",
        "--auth-poll-ms",
        "50",
        "--host-cache-ttl-ms",
        "50",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let (_router, router_addr, ready) = spawn_router_with_args(&args);
    assert!(
        ready.contains("members=api"),
        "expected members=api, got: {ready:?}"
    );
    api.wait_auth_ready();

    // Initially routes to member-a.
    let (code, body) = http_get(router_addr, "dir.apps.rvisor.local", None);
    assert_eq!(code, 200);
    assert_eq!(body, "member-a");
    assert_eq!(backend_a.accepted(), 1);
    assert_eq!(backend_b.accepted(), 0);

    // Directory swaps to member-b at version 2.
    let b_addr = backend_b.addr();
    api.update(|s| {
        s.version = 2;
        s.replicas = vec![("job-000g000000000002", b_addr, "healthy")];
    });

    // Bounded poll until host cache expires and the router reconciles member-b.
    wait_until(
        Duration::from_secs(5),
        "router to switch from member-a to member-b after host cache TTL",
        || {
            let (c, b) = http_get(router_addr, "dir.apps.rvisor.local", None);
            c == 200 && b == "member-b"
        },
    );

    // After switching, requests go exclusively to member-b; member-a receives none.
    let a_after_swap = backend_a.accepted();
    let b_after_swap = backend_b.accepted();
    for _ in 0..5 {
        let (c, b) = http_get(router_addr, "dir.apps.rvisor.local", None);
        assert_eq!(c, 200);
        assert_eq!(b, "member-b");
    }
    assert_eq!(
        backend_a.accepted(),
        a_after_swap,
        "old member-a must receive zero new connections after directory swap"
    );
    assert_eq!(backend_b.accepted(), b_after_swap + 5);

    // Directory removes all members at version 3 (scale-from-zero off).
    api.update(|s| {
        s.version = 3;
        s.replicas.clear();
    });

    // Bounded poll until host cache expires and router returns its "no ready replicas" 503.
    wait_until(
        Duration::from_secs(5),
        "router to return 503 no ready replicas after member removal",
        || {
            let (c, b) = http_get(router_addr, "dir.apps.rvisor.local", None);
            c == 503 && b.contains("no ready replicas")
        },
    );

    // Further requests return 503 and open zero connections to either old member.
    let a_after_remove = backend_a.accepted();
    let b_after_remove = backend_b.accepted();
    for _ in 0..3 {
        let (c, b) = http_get(router_addr, "dir.apps.rvisor.local", None);
        assert_eq!(c, 503);
        assert!(
            b.contains("no ready replicas"),
            "expected no ready replicas message, got: {b:?}"
        );
    }
    assert_eq!(backend_a.accepted(), a_after_remove);
    assert_eq!(backend_b.accepted(), b_after_remove);
    assert_eq!(api.state.wake_count.load(Ordering::Acquire), 0);
}

#[test]
fn cli_router_api_host_check_scale_from_zero_wake_and_subsequent_removal() {
    let backend = CountingBackend::start("woken-member");
    let api = MockDirectoryApi::start(
        "svc-cold",
        7,
        "cold.apps.rvisor.local",
        DirSnapshot {
            version: 1,
            scale_from_zero: true,
            hold_timeout_ms: Some(8_000),
            replicas: Vec::new(),
            stopped: false,
        },
    );

    let args: Vec<String> = [
        "service-router",
        "--listen",
        "127.0.0.1:0",
        "--service-id",
        "svc-cold",
        "--tenant-id",
        "7",
        "--api",
        &api.addr().to_string(),
        "--api-host-check",
        "--scale-from-zero",
        "--auth-poll-ms",
        "50",
        "--host-cache-ttl-ms",
        "50",
        "--cold-start-timeout-ms",
        "8000",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    // Declared before `_router` so on panic `_router` is killed first, closing the client socket
    // before `req_guard` joins the helper thread.
    let mut req_guard: JoinGuard<(u16, String)> = JoinGuard(None);
    let (_router, router_addr, ready) = spawn_router_with_args(&args);
    assert!(
        ready.contains("members=api"),
        "expected members=api, got: {ready:?}"
    );
    api.wait_auth_ready();

    // Send a cold request in a helper thread so the router holds it and posts a wake.
    req_guard.0 = Some(thread::spawn(move || {
        http_get(router_addr, "cold.apps.rvisor.local", None)
    }));

    // Gate on the wakeup POST and version long-poll arriving at the mock API.
    wait_until(
        Duration::from_secs(5),
        "cold request to trigger wakeup and version poll",
        || {
            api.state.wake_count.load(Ordering::Acquire) >= 1
                && api.state.version_poll_count.load(Ordering::Acquire) >= 1
        },
    );
    assert_eq!(backend.accepted(), 0);

    // Member becomes ready at version 2; wake the version long-poll so the held request releases.
    let ep = backend.addr();
    api.update(|s| {
        s.version = 2;
        s.replicas = vec![("job-000g00000000000a", ep, "healthy")];
    });

    let (code, body) = req_guard.join();
    assert_eq!(code, 200, "held cold request must succeed, body={body:?}");
    assert_eq!(body, "woken-member");
    assert_eq!(backend.accepted(), 1);

    // Now the directory removes the member at version 3. Keep a generous 3 s hold so a 1 s
    // scheduling stall in either process cannot expire the hold before `ensure_replica` posts the
    // new wake, and observe `wake_count` rising while the request is held.
    let wakes_before_remove = api.state.wake_count.load(Ordering::Acquire);
    api.update(|s| {
        s.version = 3;
        s.replicas.clear();
        s.hold_timeout_ms = Some(3_000);
    });

    // Poll until a request misses the 50 ms host cache, reconciles v3 (empty pool), and enters
    // the 3 s cold-start hold; it returns 503 when that hold times out.
    req_guard.0 = Some(thread::spawn(move || {
        loop {
            let (code, body) = http_get(router_addr, "cold.apps.rvisor.local", None);
            if code != 200 {
                return (code, body);
            }
            thread::sleep(Duration::from_millis(10));
        }
    }));

    wait_until(
        Duration::from_secs(5),
        "cold request after member removal to post a new wake",
        || api.state.wake_count.load(Ordering::Acquire) > wakes_before_remove,
    );

    // Once the new wake has arrived, v3 has reconciled and `req_guard` is held on the empty pool;
    // neither the held request nor a subsequent request may connect to the removed member.
    let accepted_after_remove = backend.accepted();
    let (code_after, _) = http_get(router_addr, "cold.apps.rvisor.local", None);
    let (code_held, _) = req_guard.join();
    assert_eq!(code_held, 503);
    assert_eq!(code_after, 503);
    assert_eq!(
        backend.accepted(),
        accepted_after_remove,
        "removed member must receive zero new connections"
    );
}

#[test]
fn cli_router_api_host_check_skips_draining_and_unhealthy_members() {
    let backend_a = CountingBackend::start("member-a");
    let backend_b = CountingBackend::start("member-b");
    let a_addr = backend_a.addr();
    let b_addr = backend_b.addr();
    let api = MockDirectoryApi::start(
        "svc-health",
        7,
        "health.apps.rvisor.local",
        DirSnapshot {
            version: 1,
            scale_from_zero: false,
            hold_timeout_ms: None,
            replicas: vec![
                ("job-000g000000000001", a_addr, "healthy"),
                ("job-000g000000000002", b_addr, "healthy"),
            ],
            stopped: false,
        },
    );

    let args: Vec<String> = [
        "service-router",
        "--listen",
        "127.0.0.1:0",
        "--service-id",
        "svc-health",
        "--tenant-id",
        "7",
        "--api",
        &api.addr().to_string(),
        "--api-host-check",
        "--auth-poll-ms",
        "50",
        "--host-cache-ttl-ms",
        "50",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let (_router, router_addr, ready) = spawn_router_with_args(&args);
    assert!(
        ready.contains("members=api"),
        "expected members=api, got: {ready:?}"
    );
    api.wait_auth_ready();

    // Both healthy siblings serve traffic under round-robin.
    for _ in 0..4 {
        let (code, _) = http_get(router_addr, "health.apps.rvisor.local", None);
        assert_eq!(code, 200);
    }
    assert_eq!(backend_a.accepted(), 2);
    assert_eq!(backend_b.accepted(), 2);

    // Mark member-a draining at version 2 while member-b stays healthy.
    api.update(|s| {
        s.version = 2;
        s.replicas = vec![
            ("job-000g000000000001", a_addr, "draining"),
            ("job-000g000000000002", b_addr, "healthy"),
        ];
    });

    // Two consecutive member-b responses prove v2 has reconciled (v1 strictly alternates).
    wait_until(
        Duration::from_secs(5),
        "router to stop selecting draining member-a",
        || {
            let r1 = http_get(router_addr, "health.apps.rvisor.local", None);
            let r2 = http_get(router_addr, "health.apps.rvisor.local", None);
            r1 == (200, "member-b".to_owned()) && r2 == (200, "member-b".to_owned())
        },
    );

    let a_during_drain = backend_a.accepted();
    let b_during_drain = backend_b.accepted();
    for _ in 0..6 {
        let (code, body) = http_get(router_addr, "health.apps.rvisor.local", None);
        assert_eq!(code, 200);
        assert_eq!(body, "member-b");
    }
    assert_eq!(
        backend_a.accepted(),
        a_during_drain,
        "draining member-a must receive zero new requests"
    );
    assert_eq!(backend_b.accepted(), b_during_drain + 6);

    // Mark member-b unhealthy and restore member-a healthy at version 3.
    api.update(|s| {
        s.version = 3;
        s.replicas = vec![
            ("job-000g000000000001", a_addr, "healthy"),
            ("job-000g000000000002", b_addr, "unhealthy"),
        ];
    });

    wait_until(
        Duration::from_secs(5),
        "router to skip unhealthy member-b and select healthy member-a",
        || http_get(router_addr, "health.apps.rvisor.local", None) == (200, "member-a".to_owned()),
    );

    let a_after_unhealthy = backend_a.accepted();
    let b_after_unhealthy = backend_b.accepted();
    for _ in 0..6 {
        let (code, body) = http_get(router_addr, "health.apps.rvisor.local", None);
        assert_eq!(code, 200);
        assert_eq!(body, "member-a");
    }
    assert_eq!(
        backend_b.accepted(),
        b_after_unhealthy,
        "unhealthy member-b must receive zero new requests"
    );
    assert_eq!(backend_a.accepted(), a_after_unhealthy + 6);
}

fn tun_args<'a>(key_path: &'a str, token_path: &'a str) -> [(&'a str, &'a str); 7] {
    [
        ("--tun", "edge0"),
        ("--tunnel-bind", "127.0.0.1:0"),
        ("--tunnel-key-file", key_path),
        ("--region", "1"),
        ("--edge-ingress-addr", "fd00:7276:3::1"),
        ("--api", "127.0.0.1:0"),
        ("--api-token-file", token_path),
    ]
}

#[test]
fn cli_router_refuses_tun_without_an_api_credential() {
    let tmp = support::temp_dir::TempDir::new();
    let path = tmp.0.join("key");
    let tok = tmp.0.join("tok");
    let secret = "aB".repeat(32);
    std::fs::write(&path, &secret).unwrap();
    std::fs::write(&tok, "edge-signer-test").unwrap();
    let args = tun_args(path.to_str().unwrap(), tok.to_str().unwrap());
    assert_tun_refused(&args[..6], "--api-token-file", &secret);
}

fn run_cli<'a>(args: impl IntoIterator<Item = &'a str>) -> Output {
    command_output(
        router_command()
            .args(["service-router", "--run-ms", "0"])
            .args(args),
        Duration::from_secs(10),
    )
    .unwrap()
}

fn assert_tun_refused(args: &[(&str, &str)], flag: &str, secret: &str) {
    check_refusal(
        run_cli(args.iter().flat_map(|&(k, v)| [k, v])),
        flag,
        secret,
    );
}

fn check_refusal(out: Output, flag: &str, secret: &str) -> String {
    let output = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
    assert_key_absent(&output, secret);
    assert!(
        !out.status.success() && !output.contains("ready"),
        "{output}"
    );
    assert!(mentions_flag(&output, flag), "missing {flag} in {output}");
    output
}

#[test]
fn cli_router_refuses_invalid_tun_credentials_before_device_creation() {
    let tmp = support::temp_dir::TempDir::new();
    let path = tmp.0.join("key");
    let good_tok = tmp.0.join("good-token");
    let secret = "aB".repeat(32);
    std::fs::write(&path, &secret).unwrap();
    std::fs::write(&good_tok, "edge-signer-test").unwrap();
    let mut options = tun_args(path.to_str().unwrap(), good_tok.to_str().unwrap());
    // Even a privileged caller cannot create this name. Also check that no
    // device with its 15-byte prefix was left behind.
    let device = format!("rt{:013x}", std::process::id());
    let invalid_device = format!("{device}x");
    options[0].1 = &invalid_device;
    let blank = tmp.0.join("blank-token");
    std::fs::write(&blank, " \n").unwrap();
    let two_words = tmp.0.join("two-words");
    std::fs::write(&two_words, "two words").unwrap();
    let bad_ctrl = tmp.0.join("bad-ctrl");
    std::fs::write(&bad_ctrl, "bad\x7fvalue").unwrap();
    let dash_tok = tmp.0.join("dash-tok");
    std::fs::write(&dash_tok, "--invalid").unwrap();
    for (token, flag, expected) in [
        (
            vec!["--api-token-file", blank.to_str().unwrap()],
            "--api-token-file",
            "is empty",
        ),
        (
            vec!["--api-key-file", blank.to_str().unwrap()],
            "--api-key-file",
            "is empty",
        ),
        (
            vec!["--router-token-file", two_words.to_str().unwrap()],
            "--router-token-file",
            "--tun requires a well-formed API credential",
        ),
        (
            vec!["--router-token-file", bad_ctrl.to_str().unwrap()],
            "--router-token-file",
            "--tun requires a well-formed API credential",
        ),
        (
            vec!["--router-token-file", dash_tok.to_str().unwrap()],
            "--router-token-file",
            "--tun requires a well-formed API credential",
        ),
        (
            vec!["--router-token-file"],
            "--router-token-file",
            "--router-token-file requires a value",
        ),
    ] {
        let args = options[..6]
            .iter()
            .flat_map(|&(k, v)| [k, v])
            .chain(token.iter().copied());
        let output = check_refusal(run_cli(args), flag, &secret);
        assert!(
            output.contains(expected) && !output.contains("create --tun device"),
            "{output}"
        );
        #[cfg(target_os = "linux")]
        assert!(
            !tappers::Interface::new(&device).unwrap().exists().unwrap(),
            "credential refusal left a TUN device"
        );
    }
}

const REJECTED_SECRET_ARGV_FLAGS: [&str; 5] = [
    "--api-token",
    "--router-token",
    "--bearer-token",
    "--wakeup-token",
    "--warden-auth-key",
];

#[test]
fn cli_rejects_raw_secret_argv_flags_with_file_and_env_hint() {
    const SENTINEL: &str = "CREDENTIAL_SENTINEL_NEVER_ECHO";
    for flag in REJECTED_SECRET_ARGV_FLAGS {
        let inline = format!("{flag}={SENTINEL}");
        for args in [vec![flag, SENTINEL], vec![inline.as_str()], vec![flag]] {
            let out = command_output(
                router_command()
                    .env("RVISOR_ROUTER_TOKEN", "env-fallback-sentinel")
                    .args(["service-router", "--run-ms", "0", "--api", "127.0.0.1:0"])
                    .args(&args),
                Duration::from_secs(10),
            )
            .unwrap();
            assert!(!out.status.success(), "{flag} ({args:?}) must be rejected");
            let output = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
            assert!(!output.contains("ready"), "{flag} started: {output}");
            assert!(
                !output.contains(SENTINEL),
                "secret echoed for {flag}: {output}"
            );
            assert!(output.contains(flag), "missing {flag} in {output}");
            assert!(
                output.contains("-file"),
                "missing *-file hint for {flag}: {output}"
            );
            assert!(
                output.contains("RVISOR_"),
                "missing env var hint for {flag}: {output}"
            );
        }
    }

    // Also verify `attach-proxy` rejects `--warden-auth-key` on CLI argv.
    for args in [
        vec!["attach-proxy", "--warden-auth-key", SENTINEL],
        vec![
            "attach-proxy",
            "--warden-auth-key=CREDENTIAL_SENTINEL_NEVER_ECHO",
        ],
    ] {
        let out = command_output(router_command().args(&args), Duration::from_secs(10)).unwrap();
        assert!(!out.status.success(), "attach-proxy {args:?} must fail");
        let output = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        assert!(!output.contains("ready"), "{output}");
        assert!(!output.contains(SENTINEL), "{output}");
        assert!(output.contains("--warden-auth-key-file"), "{output}");
        assert!(output.contains("RVISOR_WARDEN_AUTH_KEY"), "{output}");
    }
}

fn assert_missing_value(out: &Output, flag: &str, option_shaped: bool) {
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let mut message = format!("rvisor-infra-edge error: {flag} requires a value");
    if option_shaped {
        message.push_str(&format!(
            " (write {flag}=VALUE for a value that starts with --)"
        ));
    }
    assert_eq!(String::from_utf8_lossy(&out.stderr).trim_end(), message);
}

#[test]
fn cli_router_requires_equals_for_option_shaped_service_id() {
    let out = run_cli(["--service-id", "--tun"]);
    assert_missing_value(&out, "--service-id", true);
    let out = run_cli(["--service-id=--tun"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let line = stdout.trim_end();
    assert!(
        line.starts_with(
            "rvisor-infra-edge service-router ready service_id=--tun listen=127.0.0.1:"
        )
    );
    assert!(line.ends_with(" policy=least-in-flight backends=0"));
}

#[test]
fn cli_router_checks_boundaries_before_credentials_or_api_requests() {
    const ARG: &str = "rvrt_argument_sentinel";
    const ENV: &str = "rvrt_environment_sentinel";
    let tmp = support::temp_dir::TempDir::new();
    fs::write(tmp.0.join("--tun=edge0"), ARG).unwrap();
    fs::write(tmp.0.join("key"), "aB".repeat(32)).unwrap();
    fs::write(tmp.0.join("wakeup.tok"), ARG).unwrap();
    let headers = Arc::new(Mutex::new(Vec::new()));
    let received = Arc::clone(&headers);
    let api = MockApiServer::start(Arc::new(move |req| {
        received
            .lock()
            .unwrap()
            .push(req.header("Authorization").map(str::to_owned));
        MockHttpResponse::json(500, "Internal Server Error", "{}")
    }));
    let run = |tun, extra: &[&str]| {
        let mut cmd = router_command();
        cmd.current_dir(&tmp.0)
            .env("RVISOR_ROUTER_TOKEN", ENV)
            .args([
                "service-router",
                "--run-ms",
                "1000",
                "--api",
                &api.addr().to_string(),
            ]);
        if tun {
            cmd.args(
                tun_args("key", "--tun=edge0")[..5]
                    .iter()
                    .flat_map(|&(k, v)| [k, v]),
            );
        }
        command_output(cmd.args(extra), Duration::from_secs(10)).unwrap()
    };

    for (tun, extra, flag, option_shaped) in [
        (
            true,
            vec![
                "--policy=bounded-hash",
                "--hash-header",
                "--wakeup-token-file",
            ],
            "--hash-header",
            true,
        ),
        (
            true,
            vec!["--wakeup-token-file=wakeup.tok", "--api-token-file"],
            "--api-token-file",
            false,
        ),
        (
            false,
            vec![
                "--wakeup-token-file=wakeup.tok",
                "--api-token-file",
                "--tun=edge0",
            ],
            "--api-token-file",
            true,
        ),
        (false, vec!["--listen"], "--listen", false),
    ] {
        let out = run(tun, &extra);
        for stream in [&out.stdout, &out.stderr] {
            let text = String::from_utf8_lossy(stream);
            assert!(!text.contains(ARG) && !text.contains(ENV));
        }
        assert_missing_value(&out, flag, option_shaped);
        assert!(headers.lock().unwrap().is_empty(), "unexpected API request");
    }
    let out = run(false, &["--api-token-file=--tun=edge0"]);
    assert!(out.status.success());
    let output = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
    assert!(output.contains("service-router ready ") && !output.contains(" tun="));
    assert!(!output.contains(ARG) && !output.contains(ENV));
    let headers = headers.lock().unwrap();
    assert!(!headers.is_empty());
    let expected = format!("Bearer {ARG}");
    assert!(headers.iter().all(|v| v.as_deref() == Some(&expected)));
}

#[test]
fn cli_router_requires_tun_flags_together() {
    let tmp = support::temp_dir::TempDir::new();
    let path = tmp.0.join("key");
    let tok = tmp.0.join("tok");
    let secret = "aB".repeat(32);
    std::fs::write(&path, &secret).unwrap();
    std::fs::write(&tok, "edge-signer-test").unwrap();
    let args = tun_args(path.to_str().unwrap(), tok.to_str().unwrap());
    for &(option, value) in &args[1..5] {
        assert_tun_refused(&[(option, value)], option, &secret);
    }
    for &(option, _) in &args[1..6] {
        let missing: Vec<_> = args
            .iter()
            .copied()
            .filter(|(flag, _)| *flag != option)
            .collect();
        assert_tun_refused(&missing, option, &secret);
    }
    for (option, invalid) in [
        ("--tun", ""),
        ("--tun", "interface-name-too-long-for-linux"),
        ("--tunnel-bind", "bad"),
        ("--tunnel-bind", "0.0.0.0:0"),
        ("--tunnel-bind", "[::]:0"),
        ("--region", "65536"),
        ("--region", "-1"),
        ("--edge-ingress-addr", "127.0.0.1"),
        ("--edge-ingress-addr", "fd00:7276:2::1"),
    ] {
        let mut bad = args;
        bad.iter_mut().find(|(k, _)| *k == option).unwrap().1 = invalid;
        assert_tun_refused(&bad, option, &secret);
    }
}

#[test]
fn cli_router_refuses_missing_unreadable_and_malformed_key_files() {
    let tmp = support::temp_dir::TempDir::new();
    let path = tmp.0.join("key");
    let tok = tmp.0.join("tok");
    let secret = "aB".repeat(32);
    std::fs::write(&tok, "edge-signer-test").unwrap();
    let args = tun_args(path.to_str().unwrap(), tok.to_str().unwrap());
    assert_tun_refused(&args, "--tunnel-key-file", &secret);
    assert_tun_refused(
        &tun_args(tmp.0.to_str().unwrap(), tok.to_str().unwrap()),
        "--tunnel-key-file",
        &secret,
    );
    for contents in [
        secret[..62].to_string(),
        format!("{}zZ", &secret[..62]),
        format!("{secret}\nextra"),
        format!("{secret}\n\n"),
        format!("{secret}\r\n"),
        "0".repeat(64),
    ] {
        std::fs::write(&path, &contents).unwrap();
        assert_tun_refused(&args, "--tunnel-key-file", &contents[..62]);
    }
}
