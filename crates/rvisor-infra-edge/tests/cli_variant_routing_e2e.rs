#![forbid(unsafe_code)]

//! End-to-end CLI integration test for Wave 3A D6 / Issue #2900:
//! Live `rvisor-infra-edge service-router` multi-variant pool routing wired to
//! `ApiIngressDirectory` with zero static `--backend` flags, including:
//! 1. Initial live pickup of warm variant (`llama-70b`) via `X-Rvisor-Variant`,
//! 2. Scale-from-zero hold + wakeup (`POST /internal/v1/ingress/wakeup` for `svc-llm--qwen-32b`)
//!    + `PathPrefix("/qwen", strip_prefix: true)` URI rewrite + query preservation,
//! 3. Live hot-reload adding a 3rd variant (`mistral-7b`) with zero router restart,
//! 4. Live hot-reload removing `variant_routing` and falling back cleanly to primary pool.

#[allow(dead_code)]
#[path = "support/router_process.rs"]
mod router_process;
mod support;

use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use router_process::{ChildGuard, router_command};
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
    _tmp: tempfile::TempDir,
}

/// Minimal HTTP/1.1 backend on `127.0.0.1:0` that echoes `{tag}|{request_path}` in the response body.
struct EchoPathBackend {
    addr: SocketAddr,
    accepted: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    conn_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl EchoPathBackend {
    fn start(tag: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind echo backend");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let accepted = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let conn_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        let accepted_bg = Arc::clone(&accepted);
        let stop_bg = Arc::clone(&stop);
        let conns_bg = Arc::clone(&conn_threads);

        let accept_thread = thread::Builder::new()
            .name(format!("test-variant-backend-{tag}"))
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
                                let req_text = String::from_utf8_lossy(&buf);
                                let path = req_text
                                    .lines()
                                    .next()
                                    .and_then(|line| line.split_whitespace().nth(1))
                                    .unwrap_or("/");
                                let body = format!("{tag}|{path}");
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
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
            .expect("spawn echo backend");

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

impl Drop for EchoPathBackend {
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

struct VariantSpec {
    variant: &'static str,
    service_id: &'static str,
    scale_from_zero: bool,
    replicas: Vec<(&'static str, SocketAddr)>,
}

struct VariantDirSnapshot {
    version: u64,
    primary_replicas: Vec<(&'static str, SocketAddr)>,
    variants: Option<Vec<VariantSpec>>,
    stopped: bool,
}

struct MockVariantApiState {
    snap: Mutex<VariantDirSnapshot>,
    cv: Condvar,
    auth_polls: AtomicUsize,
    version_polls: AtomicUsize,
    woken_services: Mutex<Vec<String>>,
}

struct MockVariantApi {
    state: Arc<MockVariantApiState>,
    server: Option<MockApiServer>,
}

impl MockVariantApi {
    fn start(initial: VariantDirSnapshot) -> Self {
        let state = Arc::new(MockVariantApiState {
            snap: Mutex::new(initial),
            cv: Condvar::new(),
            auth_polls: AtomicUsize::new(0),
            version_polls: AtomicUsize::new(0),
            woken_services: Mutex::new(Vec::new()),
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
                            r#"{{"auth_mode":"public","auth_required":false,"directory_epoch":"{DEFAULT_DIRECTORY_EPOCH}","directory_version":{ver},"max_age_ms":60000,"service_id":"svc-llm","tenant_id":42,"token_hash":"rvisor-service-token-v1","token_version":1,"tokens":[]}}"#
                        ),
                    )
                }
                ("GET", "/internal/v1/ingress/lookup") => {
                    let host = req.query_param("host").unwrap_or_default();
                    let guard = st.snap.lock().unwrap();
                    if host != "llm.apps.rvisor.local" {
                        return MockHttpResponse::api_error(
                            404,
                            "Not Found",
                            "not_found",
                            DEFAULT_DIRECTORY_EPOCH,
                            guard.version,
                        );
                    }
                    let primary_reps: Vec<String> = guard
                        .primary_replicas
                        .iter()
                        .map(|(jid, ep)| {
                            format!(r#"{{"job_id":"{jid}","endpoint":"{ep}","state":"ready"}}"#)
                        })
                        .collect();

                    let variant_fields = if let Some(ref variants) = guard.variants {
                        let v_entries: Vec<String> = variants
                            .iter()
                            .map(|v| {
                                let reps: Vec<String> = v
                                    .replicas
                                    .iter()
                                    .map(|(jid, ep)| {
                                        format!(
                                            r#"{{"job_id":"{jid}","endpoint":"{ep}","state":"ready"}}"#
                                        )
                                    })
                                    .collect();
                                format!(
                                    r#"{{
                                        "variant": "{}",
                                        "target": {{
                                            "service_id": "{}",
                                            "tenant_id": 42,
                                            "balancing_policy": "round_robin",
                                            "scale_from_zero": {},
                                            "drain_timeout_ms": 5000,
                                            "replicas": [{}]
                                        }}
                                    }}"#,
                                    v.variant,
                                    v.service_id,
                                    v.scale_from_zero,
                                    reps.join(",")
                                )
                            })
                            .collect();
                        format!(
                            r#","default_variant":"llama-70b","variant_rules":[{{"kind":"header_dispatch","header_name":"x-rvisor-variant"}},{{"kind":"path_prefix","prefix":"/qwen","strip_prefix":true,"variant":"qwen-32b"}}],"variants":[{}]"#,
                            v_entries.join(",")
                        )
                    } else {
                        String::new()
                    };

                    let body = format!(
                        r#"{{
                            "routable": true,
                            "hostname": "llm.apps.rvisor.local",
                            "directory_epoch": "{DEFAULT_DIRECTORY_EPOCH}",
                            "directory_version": {},
                            "tenant_id": 42,
                            "domain_kind": "platform_wildcard",
                            "exposure_mode": "shared_proxy",
                            "cert_id": null,
                            "cert_tenant_id": null,
                            "ownership_state": "platform_wildcard",
                            "target": {{
                                "kind": "replica_pool",
                                "service_id": "svc-llm",
                                "tenant_id": 42,
                                "balancing_policy": "round_robin",
                                "scale_from_zero": true,
                                "drain_timeout_ms": 5000,
                                "replicas": [{}]{}
                            }}
                        }}"#,
                        guard.version,
                        primary_reps.join(","),
                        variant_fields
                    );
                    MockHttpResponse::json(200, "OK", body)
                }
                ("POST", "/internal/v1/ingress/wakeup") => {
                    let body_str = String::from_utf8_lossy(&req.body);
                    if let Some(svc_id) = extract_json_str(&body_str, "service_id") {
                        st.woken_services.lock().unwrap().push(svc_id);
                    }
                    let ver = st.snap.lock().unwrap().version;
                    MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, ver)
                }
                ("GET", "/internal/v1/ingress/version") => {
                    st.version_polls.fetch_add(1, Ordering::AcqRel);
                    let after = req
                        .query_param("after")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    let timeout_ms = req
                        .query_param("timeout_ms")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(1_000)
                        .min(5_000);
                    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                    let mut guard = st.snap.lock().unwrap();
                    while !guard.stopped && guard.version <= after {
                        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                            break;
                        };
                        if left.is_zero() {
                            break;
                        }
                        let (g, _) = st.cv.wait_timeout(guard, left).unwrap();
                        guard = g;
                    }
                    MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, guard.version)
                }
                _ => MockHttpResponse::api_error(
                    404,
                    "Not Found",
                    "not_found",
                    DEFAULT_DIRECTORY_EPOCH,
                    st.snap.lock().unwrap().version,
                ),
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

    fn update(&self, f: impl FnOnce(&mut VariantDirSnapshot)) {
        let mut guard = self.state.snap.lock().unwrap();
        f(&mut guard);
        self.state.cv.notify_all();
    }

    fn wait_auth_ready(&self) {
        wait_until(Duration::from_secs(5), "service-auth poll", || {
            self.state.auth_polls.load(Ordering::Acquire) >= 1
        });
    }

    fn has_wakeup_for(&self, service_id: &str) -> bool {
        self.state
            .woken_services
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == service_id)
    }
}

impl Drop for MockVariantApi {
    fn drop(&mut self) {
        {
            let mut guard = self.state.snap.lock().unwrap();
            guard.stopped = true;
            self.state.cv.notify_all();
        }
        let _ = self.server.take();
    }
}

fn extract_json_str(body: &str, key: &str) -> Option<String> {
    let needle = format!(r#""{key}":"#);
    let idx = body.find(&needle)?;
    let rest = body[idx + needle.len()..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn wait_until(limit: Duration, what: &str, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < limit, "{what}: timed out after {limit:?}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn http_get_with_headers(
    router: SocketAddr,
    host: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
) -> (u16, String) {
    let mut s = TcpStream::connect_timeout(&router, Duration::from_secs(5)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for &(k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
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

fn spawn_service_router_cli(api_addr: SocketAddr) -> (RouterChild, SocketAddr) {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let key_file = tmp.path().join("api.key");
    fs::write(&key_file, "test-api-key-variant-e2e\n").expect("write api key file");
    let log = tmp.path().join("router.log");
    let file = File::create(&log).expect("create router log");

    let args = vec![
        "service-router".to_owned(),
        "--listen".to_owned(),
        "127.0.0.1:0".to_owned(),
        "--service-id".to_owned(),
        "svc-llm".to_owned(),
        "--tenant-id".to_owned(),
        "42".to_owned(),
        "--policy".to_owned(),
        "round-robin".to_owned(),
        "--api".to_owned(),
        api_addr.to_string(),
        "--api-key-file".to_owned(),
        key_file.to_string_lossy().into_owned(),
        "--api-host-check".to_owned(),
        "--host-cache-ttl-ms".to_owned(),
        "100".to_owned(),
        "--scale-from-zero".to_owned(),
        "--cold-start-timeout-ms".to_owned(),
        "5000".to_owned(),
        "--auth-poll-ms".to_owned(),
        "50".to_owned(),
    ];

    let mut child = RouterChild {
        child: ChildGuard(
            router_command()
                .args(&args)
                .stdin(Stdio::null())
                .stderr(file.try_clone().unwrap())
                .stdout(file)
                .spawn()
                .expect("spawn service-router"),
        ),
        _tmp: tmp,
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

    assert!(
        line.contains("members=api") && !line.contains("backends="),
        "expected members=api in ready line, got: {line:?}"
    );
    let addr = line
        .split_whitespace()
        .find_map(|w| w.strip_prefix("listen="))
        .unwrap_or_else(|| panic!("no listen= in {line:?}"))
        .parse()
        .unwrap();
    (child, addr)
}

#[test]
fn cli_service_router_live_variant_routing_wakeup_and_hot_reload() {
    let backend_a = EchoPathBackend::start("backend-a");
    let backend_b = EchoPathBackend::start("backend-b");
    let backend_c = EchoPathBackend::start("backend-c");
    let backend_d = EchoPathBackend::start("backend-d");

    let api = MockVariantApi::start(VariantDirSnapshot {
        version: 1,
        primary_replicas: Vec::new(),
        variants: Some(vec![
            VariantSpec {
                variant: "llama-70b",
                service_id: "svc-llm--llama-70b",
                scale_from_zero: true,
                replicas: vec![("job-000g000000000001", backend_a.addr())],
            },
            VariantSpec {
                variant: "qwen-32b",
                service_id: "svc-llm--qwen-32b",
                scale_from_zero: true,
                replicas: Vec::new(),
            },
        ]),
        stopped: false,
    });

    // Declare JoinGuard BEFORE `_router` so on panic `_router` is killed first (closing client sockets)
    // before `cold_req` joins its thread.
    let mut cold_req: JoinGuard<(u16, String)> = JoinGuard(None);
    let (_router, router_addr) = spawn_service_router_cli(api.addr());
    api.wait_auth_ready();

    // 1. First HTTP request with X-Rvisor-Variant: llama-70b hits backend A (ZERO --backend flags!).
    let (code, body) = http_get_with_headers(
        router_addr,
        "llm.apps.rvisor.local",
        "/v1/completions",
        &[("X-Rvisor-Variant", "llama-70b")],
    );
    assert_eq!(code, 200, "llama-70b warm request failed: {body:?}");
    assert_eq!(body, "backend-a|/v1/completions");
    assert_eq!(backend_a.accepted(), 1);
    assert_eq!(backend_b.accepted(), 0);

    // 2. Request to /qwen/v1/chat?stream=true holds in scale-from-zero, wakes svc-llm--qwen-32b,
    //    and reaches backend B with stripped path /v1/chat?stream=true.
    cold_req.0 = Some(thread::spawn(move || {
        http_get_with_headers(
            router_addr,
            "llm.apps.rvisor.local",
            "/qwen/v1/chat?stream=true",
            &[],
        )
    }));

    wait_until(
        Duration::from_secs(5),
        "cold qwen-32b request to trigger wakeup and version poll",
        || {
            api.has_wakeup_for("svc-llm--qwen-32b")
                && api.state.version_polls.load(Ordering::Acquire) >= 1
        },
    );
    assert_eq!(backend_b.accepted(), 0);

    let b_addr = backend_b.addr();
    api.update(|s| {
        s.version = 2;
        if let Some(ref mut variants) = s.variants {
            for v in variants.iter_mut() {
                if v.variant == "qwen-32b" {
                    v.replicas = vec![("job-000g000000000002", b_addr)];
                }
            }
        }
    });

    let (code, body) = cold_req.join();
    assert_eq!(code, 200, "woken qwen-32b request failed: {body:?}");
    assert_eq!(body, "backend-b|/v1/chat?stream=true");
    assert_eq!(backend_b.accepted(), 1);

    // 3. Hot-reload: add 3rd variant `mistral-7b` -> backend C with ZERO router restart!
    let c_addr = backend_c.addr();
    api.update(|s| {
        s.version = 3;
        if let Some(ref mut variants) = s.variants {
            variants.push(VariantSpec {
                variant: "mistral-7b",
                service_id: "svc-llm--mistral-7b",
                scale_from_zero: true,
                replicas: vec![("job-000g000000000003", c_addr)],
            });
        }
    });

    wait_until(
        Duration::from_secs(5),
        "router to hot-reload mistral-7b after host cache TTL",
        || {
            let (c, b) = http_get_with_headers(
                router_addr,
                "llm.apps.rvisor.local",
                "/v1/models",
                &[("X-Rvisor-Variant", "mistral-7b")],
            );
            c == 200 && b == "backend-c|/v1/models"
        },
    );
    assert!(backend_c.accepted() >= 1);

    // 4. Hot-reload: remove variant_routing and provide primary pool replica (backend D).
    let d_addr = backend_d.addr();
    api.update(|s| {
        s.version = 4;
        s.variants = None;
        s.primary_replicas = vec![("job-000g000000000004", d_addr)];
    });

    wait_until(
        Duration::from_secs(5),
        "router to disable variant routing and route to primary pool backend D",
        || {
            let (c, b) =
                http_get_with_headers(router_addr, "llm.apps.rvisor.local", "/primary", &[]);
            c == 200 && b == "backend-d|/primary"
        },
    );
    assert!(backend_d.accepted() >= 1);
}
