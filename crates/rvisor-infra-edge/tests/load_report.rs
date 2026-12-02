#![forbid(unsafe_code)]

//! Integration tests for [`rvisor_infra_edge::load_report::LoadReporter`] and the extended
//! cold-start hold ceiling.
//!
//! All tests use `127.0.0.1:0`, gated synchronization (no fixed sleeps for correctness), RAII
//! thread join guards, and the shared [`support::MockApiServer`] + [`support::WakeRecorder`].

mod support;

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_edge::api_client::{
    ApiClientConfig, ApiIngressDirectory, ApiIngressDirectoryConfig, ApiReplicaWakeup,
};
use rvisor_infra_edge::load_report::{LoadReporter, LoadReporterConfig};
use rvisor_infra_edge::proxy_tier::{
    BalancingPolicy, IngressDirectory, ReplicaWakeup, RequestContext, ScaleFromZeroConfig,
    ScaleFromZeroCoordinator, ServicePool, WakeDemand,
};
use rvisor_infra_edge::service_router::{ServiceAuthConfig, ServiceRouter, ServiceRouterConfig};
use rvisor_protocol::JobId;
use support::{DEFAULT_DIRECTORY_EPOCH, MockApiServer, MockHttpResponse, WakeRecorder};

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

struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    fn closed() -> Self {
        Self {
            open: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.cv.notify_all();
    }

    fn wait(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let mut guard = self.open.lock().unwrap();
        while !*guard {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if left.is_zero() {
                return false;
            }
            let (g, _) = self.cv.wait_timeout(guard, left).unwrap();
            guard = g;
        }
        true
    }

    /// Sleep for `delay` unless the gate is opened earlier (used to make mock delays abortable on drop).
    fn wait_delay(&self, delay: Duration) {
        let deadline = Instant::now() + delay;
        let mut guard = self.open.lock().unwrap();
        while !*guard {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            if left.is_zero() {
                return;
            }
            let (g, _) = self.cv.wait_timeout(guard, left).unwrap();
            guard = g;
        }
    }
}

struct OpenGateOnDrop(Arc<Gate>);

impl Drop for OpenGateOnDrop {
    fn drop(&mut self) {
        self.0.open();
    }
}

/// Minimal HTTP/1.1 backend on `127.0.0.1:0` that optionally holds every request open on a gate.
struct GatedBackend {
    addr: SocketAddr,
    entered: Arc<(Mutex<usize>, Condvar)>,
    gate: Arc<Gate>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    conn_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl GatedBackend {
    fn start(tag: &'static str, initially_open: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind gated backend");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let entered = Arc::new((Mutex::new(0usize), Condvar::new()));
        let gate = Arc::new(Gate::closed());
        if initially_open {
            gate.open();
        }
        let stop = Arc::new(AtomicBool::new(false));
        let conn_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        let entered_bg = Arc::clone(&entered);
        let gate_bg = Arc::clone(&gate);
        let stop_bg = Arc::clone(&stop);
        let conns_bg = Arc::clone(&conn_threads);

        let accept_thread = thread::Builder::new()
            .name(format!("test-gated-backend-{tag}"))
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            if stop_bg.load(Ordering::Acquire) {
                                let _ = stream.shutdown(Shutdown::Both);
                                break;
                            }
                            let entered_c = Arc::clone(&entered_bg);
                            let gate_c = Arc::clone(&gate_bg);
                            let jh = thread::spawn(move || {
                                let _ = stream.set_nodelay(true);
                                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                                let mut buf = Vec::with_capacity(1024);
                                let mut chunk = [0u8; 512];
                                while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16384
                                {
                                    match stream.read(&mut chunk) {
                                        Ok(0) => return,
                                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                                            continue;
                                        }
                                        Err(_) => return,
                                    }
                                }
                                {
                                    let mut count = entered_c.0.lock().unwrap();
                                    *count += 1;
                                    entered_c.1.notify_all();
                                }
                                gate_c.wait(Duration::from_secs(15));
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
            .expect("spawn gated backend");

        Self {
            addr,
            entered,
            gate,
            stop,
            accept_thread: Some(accept_thread),
            conn_threads,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn wait_entered(&self, target: usize, limit: Duration) {
        let deadline = Instant::now() + limit;
        let mut guard = self.entered.0.lock().unwrap();
        while *guard < target {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                panic!(
                    "timed out waiting for backend to accept {target} requests (got {})",
                    *guard
                );
            };
            if left.is_zero() {
                panic!(
                    "timed out waiting for backend to accept {target} requests (got {})",
                    *guard
                );
            }
            let (g, _) = self.entered.1.wait_timeout(guard, left).unwrap();
            guard = g;
        }
    }

    fn release(&self) {
        self.gate.open();
    }
}

impl Drop for GatedBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.gate.open();
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        let handles = std::mem::take(&mut *self.conn_threads.lock().unwrap());
        for h in handles {
            let _ = h.join();
        }
    }
}

fn http_get(router: SocketAddr, host: &str) -> (u16, String) {
    let mut s =
        TcpStream::connect_timeout(&router, Duration::from_secs(5)).expect("connect router");
    s.set_nodelay(true).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    let req = format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let code = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("bad HTTP response: {text:?}"));
    (code, body.to_owned())
}

fn wait_until(limit: Duration, what: &str, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < limit, "{what}: timed out after {limit:?}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn lookup_pool_json(
    host: &str,
    service_id: &str,
    tenant_id: u64,
    version: u64,
    hold_timeout_ms: Option<u64>,
    replica: Option<(&str, SocketAddr)>,
) -> String {
    let reps = match replica {
        Some((jid, ep)) => format!(r#"[{{"job_id":"{jid}","endpoint":"{ep}","state":"healthy"}}]"#),
        None => "[]".to_owned(),
    };
    let hold_field = match hold_timeout_ms {
        Some(ms) => format!(r#","hold_timeout_ms":{ms}"#),
        None => String::new(),
    };
    format!(
        r#"{{
            "routable": true,
            "hostname": "{host}",
            "directory_epoch": "{DEFAULT_DIRECTORY_EPOCH}",
            "directory_version": {version},
            "tenant_id": {tenant_id},
            "domain_kind": "platform_wildcard",
            "exposure_mode": "shared_proxy",
            "cert_id": null,
            "cert_tenant_id": null,
            "ownership_state": "platform_wildcard",
            "target": {{
                "kind": "replica_pool",
                "service_id": "{service_id}",
                "tenant_id": {tenant_id},
                "network_id": 1,
                "balancing_policy": "least_in_flight",
                "scale_from_zero": true,
                "drain_timeout_ms": 5000{hold_field},
                "replicas": {reps}
            }}
        }}"#
    )
}

struct VersionHub {
    state: Mutex<(u64, bool)>,
    cv: Condvar,
}

impl VersionHub {
    fn new(initial: u64) -> Self {
        Self {
            state: Mutex::new((initial, false)),
            cv: Condvar::new(),
        }
    }

    fn version(&self) -> u64 {
        self.state.lock().unwrap().0
    }

    fn set_version(&self, ver: u64) {
        self.state.lock().unwrap().0 = ver;
        self.cv.notify_all();
    }

    fn wait_after(&self, after: u64, timeout: Duration) -> u64 {
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        while !st.1 && st.0 <= after {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if left.is_zero() {
                break;
            }
            let (g, _) = self.cv.wait_timeout(st, left).unwrap();
            st = g;
        }
        st.0
    }

    fn shutdown(&self) {
        self.state.lock().unwrap().1 = true;
        self.cv.notify_all();
    }
}

struct ShutdownHubOnDrop(Arc<VersionHub>);

impl Drop for ShutdownHubOnDrop {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

// ===========================================================================
// Test 1: Warm service with one request in flight
// ===========================================================================

#[test]
fn warm_service_in_flight_reports_at_period_and_stops_when_idle() {
    let period = Duration::from_millis(120);
    let expected_timeout_ms = (period.as_millis() * 3) as u64;
    let mut req_guard: JoinGuard<(u16, String)> = JoinGuard(None);
    let backend = GatedBackend::start("warm-ok", false);
    let backend_addr = backend.addr();
    let recorder = Arc::new(WakeRecorder::new());
    let rec_bg = Arc::clone(&recorder);

    let api = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => MockHttpResponse::json(
                200,
                "OK",
                lookup_pool_json(
                    "warm.apps.rvisor.test",
                    "svc-warm",
                    1,
                    1,
                    None,
                    Some(("job-000g000000000001", backend_addr)),
                ),
            ),
            ("POST", "/v1/internal/ingress/wakeup") => {
                rec_bg.record_raw(&req.body);
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, 1)
            }
            _ => MockHttpResponse::api_error(
                404,
                "Not Found",
                "not_found",
                DEFAULT_DIRECTORY_EPOCH,
                1,
            ),
        }
    }));

    let api_cfg = ApiClientConfig::new(api.addr());
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        api_cfg.clone(),
    )));
    let pool = Arc::new(ServicePool::new(
        "svc-warm".into(),
        1,
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    pool.add_replica(JobId::new(1, 1), backend_addr);
    dir.adopt_service_pool(Arc::clone(&pool))
        .expect("adopt warm pool");

    let reporter = Arc::new(
        LoadReporter::start(
            LoadReporterConfig::new(api_cfg).with_period(period),
            &dir,
            None,
        )
        .expect("start reporter"),
    );

    let router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: "svc-warm".into(),
            tenant_id: 1,
            worker_threads: 2,
            auth: ServiceAuthConfig::Public,
            service_hosts: Some(Arc::clone(&dir) as Arc<dyn IngressDirectory>),
            load_reporter: Some(Arc::clone(&reporter)),
            ..ServiceRouterConfig::default()
        },
        Arc::clone(&pool),
    )
    .expect("start router");
    let router_addr = router.local_addr();

    req_guard.0 = Some(thread::spawn(move || {
        http_get(router_addr, "warm.apps.rvisor.test")
    }));
    backend.wait_entered(1, Duration::from_secs(5));
    assert_eq!(pool.total_in_flight(), 1);

    let base_count = recorder.len();
    let window_start = Instant::now();
    let seen = recorder.wait_until(
        Duration::from_secs(5),
        "at least 3 periodic load reports for warm service",
        |entries| entries.len() >= base_count + 3,
    );
    let window_elapsed = window_start.elapsed();
    let window_reports = &seen[base_count..];

    let max_expected = (window_elapsed.as_millis() / period.as_millis()) as usize + 2;
    assert!(
        window_reports.len() >= 3 && window_reports.len() <= max_expected,
        "expected 3..={max_expected} reports in {window_elapsed:?}, got {}",
        window_reports.len()
    );
    for entry in &seen {
        assert_eq!(entry.service_id, "svc-warm");
        assert_eq!(entry.queued, 0);
        assert_eq!(entry.in_flight, 1);
        assert_eq!(entry.timeout_ms, expected_timeout_ms);
        assert!(!entry.wait);
    }
    wait_until(
        Duration::from_secs(5),
        "reporter to observe 202 for all 3 reports",
        || reporter.reports_sent() >= seen.len() as u64,
    );
    assert_eq!(reporter.reports_failed(), 0);

    // End the request and verify reports stop within two periods and remain flat over three more.
    backend.release();
    let (code, body) = req_guard.join();
    assert_eq!((code, body.as_str()), (200, "warm-ok"));
    wait_until(Duration::from_secs(5), "in-flight to drain to 0", || {
        pool.total_in_flight() == 0
    });

    // Wait two periods for any in-flight report to settle, then assert flat over three periods.
    let settle_gate = Gate::closed();
    settle_gate.wait_delay(period * 2);
    let count_after_settle = recorder.len();
    recorder.assert_quiet_for(
        count_after_settle,
        period * 3,
        "warm service reports must stop once idle",
    );

    drop(router);
    assert!(reporter.is_stopped());
}

// ===========================================================================
// Test 2: Cold service held -> periodic reports -> ready -> in-flight -> stops
// ===========================================================================

#[test]
fn cold_service_held_reports_then_in_flight_then_stops() {
    let period = Duration::from_millis(120);
    let expected_report_timeout_ms = (period.as_millis() * 3) as u64;
    let hold_timeout_ms = 5_000u64;

    let mut req_guard: JoinGuard<(u16, String)> = JoinGuard(None);
    let backend = GatedBackend::start("cold-ok", false);
    let backend_addr = backend.addr();
    let recorder = Arc::new(WakeRecorder::new());
    let hub = Arc::new(VersionHub::new(1));
    let _hub_guard = ShutdownHubOnDrop(Arc::clone(&hub));
    let ready = Arc::new(AtomicBool::new(false));

    let rec_bg = Arc::clone(&recorder);
    let hub_bg = Arc::clone(&hub);
    let ready_bg = Arc::clone(&ready);

    let api = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let ver = hub_bg.version();
                let rep = ready_bg
                    .load(Ordering::Acquire)
                    .then_some(("job-000g000000000002", backend_addr));
                MockHttpResponse::json(
                    200,
                    "OK",
                    lookup_pool_json(
                        "cold.apps.rvisor.test",
                        "svc-cold",
                        2,
                        ver,
                        Some(hold_timeout_ms),
                        rep,
                    ),
                )
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                rec_bg.record_raw(&req.body);
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, hub_bg.version())
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let timeout_ms = req
                    .query_param("timeout_ms")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(2_000)
                    .min(2_000);
                let ver = hub_bg.wait_after(after, Duration::from_millis(timeout_ms));
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            _ => MockHttpResponse::api_error(
                404,
                "Not Found",
                "not_found",
                DEFAULT_DIRECTORY_EPOCH,
                hub_bg.version(),
            ),
        }
    }));

    let api_cfg = ApiClientConfig::new(api.addr());
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        api_cfg.clone(),
    )));
    let pool = Arc::new(ServicePool::new(
        "svc-cold".into(),
        2,
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    dir.adopt_service_pool(Arc::clone(&pool))
        .expect("adopt cold pool");

    let api_wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg.clone(), Arc::clone(&dir)));
    let wakeup: Arc<dyn ReplicaWakeup> = Arc::clone(&api_wakeup) as Arc<dyn ReplicaWakeup>;
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_millis(hold_timeout_ms),
            ..ScaleFromZeroConfig::with_load_reporter()
        },
        Arc::clone(&wakeup),
    ));
    api_wakeup.attach_coordinator(Arc::clone(&coord));

    let reporter = Arc::new(
        LoadReporter::start(
            LoadReporterConfig::new(api_cfg).with_period(period),
            &dir,
            Some(&coord),
        )
        .expect("start reporter"),
    );

    let router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: "svc-cold".into(),
            tenant_id: 2,
            worker_threads: 2,
            auth: ServiceAuthConfig::Public,
            service_hosts: Some(Arc::clone(&dir) as Arc<dyn IngressDirectory>),
            scale_from_zero: Some((Arc::clone(&coord), Arc::clone(&wakeup))),
            load_reporter: Some(Arc::clone(&reporter)),
            ..ServiceRouterConfig::default()
        },
        Arc::clone(&pool),
    )
    .expect("start router");
    let router_addr = router.local_addr();

    req_guard.0 = Some(thread::spawn(move || {
        http_get(router_addr, "cold.apps.rvisor.test")
    }));

    // Wait for initial wake + at least 2 periodic reports while held.
    let held_posts = recorder.wait_until(
        Duration::from_secs(5),
        "the wake and 2 periodic held reports",
        |entries| {
            entries.iter().any(|p| p.timeout_ms == hold_timeout_ms)
                && entries
                    .iter()
                    .filter(|p| p.timeout_ms == expected_report_timeout_ms)
                    .count()
                    >= 2
        },
    );
    assert_eq!(coord.held_count("svc-cold"), 1);
    // The wake and the first report race, so tell them apart by `timeout_ms`, not by position.
    assert_ne!(hold_timeout_ms, expected_report_timeout_ms);
    for post in &held_posts {
        assert_eq!(post.service_id, "svc-cold");
        assert_eq!(post.queued, 1);
        assert_eq!(post.in_flight, 0);
        assert!(!post.wait);
    }
    let wakes = held_posts
        .iter()
        .filter(|p| p.timeout_ms == hold_timeout_ms)
        .count();
    let reports = held_posts
        .iter()
        .filter(|p| p.timeout_ms == expected_report_timeout_ms)
        .count();
    assert_eq!(wakes, 1, "exactly one wake post: {held_posts:?}");
    assert_eq!(reports, held_posts.len() - 1, "the rest are reports");
    assert!(reports >= 2);

    // Make the replica ready; the held request is proxied and held open at the gated backend.
    ready.store(true, Ordering::Release);
    hub.set_version(2);
    backend.wait_entered(1, Duration::from_secs(5));
    wait_until(Duration::from_secs(5), "held=0 and in_flight=1", || {
        coord.held_count("svc-cold") == 0 && pool.total_in_flight() == 1
    });

    // Periodic reports now show queued: 0, in_flight: 1.
    let after_proxy = recorder.wait_until(
        Duration::from_secs(5),
        "periodic reports showing queued=0 in_flight=1",
        |entries| {
            entries
                .iter()
                .filter(|e| {
                    e.service_id == "svc-cold"
                        && e.queued == 0
                        && e.in_flight == 1
                        && e.timeout_ms == expected_report_timeout_ms
                        && !e.wait
                })
                .count()
                >= 2
        },
    );
    assert!(
        after_proxy.iter().any(|e| e.queued == 0
            && e.in_flight == 1
            && e.timeout_ms == expected_report_timeout_ms)
    );

    // Finish the proxied request and confirm reports stop.
    backend.release();
    let (code, body) = req_guard.join();
    assert_eq!((code, body.as_str()), (200, "cold-ok"));
    wait_until(Duration::from_secs(5), "in-flight to drain to 0", || {
        pool.total_in_flight() == 0
    });

    let settle_gate = Gate::closed();
    settle_gate.wait_delay(period * 2);
    let count_after_settle = recorder.len();
    recorder.assert_quiet_for(
        count_after_settle,
        period * 3,
        "reports must stop after cold-started request finishes",
    );

    drop(router);
    assert!(reporter.is_stopped());
}

// ===========================================================================
// Test 3: Hold outlasts demand TTL under periodic reports (scaled down: 3 s ceiling, 2.5 s wake)
// ===========================================================================

#[test]
fn hold_outlasts_short_demand_ttl_with_periodic_reports() {
    let period = Duration::from_millis(200);
    let expected_report_timeout_ms = (period.as_millis() * 3) as u64; // 600 ms
    let hold_ceiling = Duration::from_secs(3);
    let wake_delay = Duration::from_millis(2_500);

    let mut req_guard: JoinGuard<(u16, String)> = JoinGuard(None);
    let backend = GatedBackend::start("long-hold-ok", true);
    let backend_addr = backend.addr();
    let recorder = Arc::new(WakeRecorder::new());
    let hub = Arc::new(VersionHub::new(1));
    let _hub_guard = ShutdownHubOnDrop(Arc::clone(&hub));
    let ready = Arc::new(AtomicBool::new(false));
    let stop_gate = Arc::new(Gate::closed());
    let _stop_guard = OpenGateOnDrop(Arc::clone(&stop_gate));

    let rec_bg = Arc::clone(&recorder);
    let hub_bg = Arc::clone(&hub);
    let ready_bg = Arc::clone(&ready);

    let api = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let ver = hub_bg.version();
                let rep = ready_bg
                    .load(Ordering::Acquire)
                    .then_some(("job-000g000000000003", backend_addr));
                MockHttpResponse::json(
                    200,
                    "OK",
                    lookup_pool_json(
                        "long.apps.rvisor.test",
                        "svc-long",
                        3,
                        ver,
                        Some(hold_ceiling.as_millis() as u64),
                        rep,
                    ),
                )
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                rec_bg.record_raw(&req.body);
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, hub_bg.version())
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let timeout_ms = req
                    .query_param("timeout_ms")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(3_000)
                    .min(3_000);
                let ver = hub_bg.wait_after(after, Duration::from_millis(timeout_ms));
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            _ => MockHttpResponse::api_error(
                404,
                "Not Found",
                "not_found",
                DEFAULT_DIRECTORY_EPOCH,
                hub_bg.version(),
            ),
        }
    }));

    let api_cfg = ApiClientConfig::new(api.addr());
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        api_cfg.clone(),
    )));
    let pool = Arc::new(ServicePool::new(
        "svc-long".into(),
        3,
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    dir.adopt_service_pool(Arc::clone(&pool))
        .expect("adopt long pool");

    let api_wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg.clone(), Arc::clone(&dir)));
    let wakeup: Arc<dyn ReplicaWakeup> = Arc::clone(&api_wakeup) as Arc<dyn ReplicaWakeup>;
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: hold_ceiling,
            max_cold_start_timeout: hold_ceiling,
            ..ScaleFromZeroConfig::default()
        },
        Arc::clone(&wakeup),
    ));
    api_wakeup.attach_coordinator(Arc::clone(&coord));

    let reporter = Arc::new(
        LoadReporter::start(
            LoadReporterConfig::new(api_cfg).with_period(period),
            &dir,
            Some(&coord),
        )
        .expect("start reporter"),
    );

    let router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: "svc-long".into(),
            tenant_id: 3,
            worker_threads: 2,
            auth: ServiceAuthConfig::Public,
            service_hosts: Some(Arc::clone(&dir) as Arc<dyn IngressDirectory>),
            scale_from_zero: Some((Arc::clone(&coord), Arc::clone(&wakeup))),
            load_reporter: Some(Arc::clone(&reporter)),
            ..ServiceRouterConfig::default()
        },
        Arc::clone(&pool),
    )
    .expect("start router");
    let router_addr = router.local_addr();

    req_guard.0 = Some(thread::spawn(move || {
        http_get(router_addr, "long.apps.rvisor.test")
    }));

    // Wait for the wake post (told from a report by its `timeout_ms`), then make the replica
    // ready after 2.5 s.
    let wake_timeout_ms = hold_ceiling.as_millis() as u64;
    assert_ne!(wake_timeout_ms, expected_report_timeout_ms);
    let seen = recorder.wait_until(Duration::from_secs(5), "wake post", |e| {
        e.iter().any(|p| p.timeout_ms == wake_timeout_ms)
    });
    let wake = seen
        .iter()
        .find(|p| p.timeout_ms == wake_timeout_ms)
        .expect("wake post");
    let wake_at = wake.arrived_at;
    assert_eq!(wake.queued, 1);

    stop_gate.wait_delay(wake_delay);
    let ready_at = Instant::now();
    ready.store(true, Ordering::Release);
    hub.set_version(2);

    let (code, body) = req_guard.join();
    assert_eq!((code, body.as_str()), (200, "long-hold-ok"));

    let all = recorder.snapshot();
    let held_posts: Vec<_> = all
        .iter()
        .filter(|e| e.service_id == "svc-long" && e.queued == 1 && e.arrived_at <= ready_at)
        .collect();
    let periodic_reports: Vec<_> = held_posts
        .iter()
        .filter(|e| e.timeout_ms == expected_report_timeout_ms)
        .collect();

    let hold_ms = ready_at.saturating_duration_since(wake_at).as_millis();
    let min_expected_reports = ((hold_ms / period.as_millis()) as usize).saturating_sub(2);
    assert!(
        periodic_reports.len() >= min_expected_reports,
        "expected >= {min_expected_reports} periodic reports during {hold_ms} ms hold, got {}",
        periodic_reports.len()
    );
    // Demand entry TTL is 3 * period; verify no gap during the hold ever reached 3 * period.
    for pair in held_posts.windows(2) {
        let gap = pair[1]
            .arrived_at
            .saturating_duration_since(pair[0].arrived_at);
        assert!(
            gap < period * 3,
            "gap between held reports ({gap:?}) exceeded demand TTL ({:?}); posts={held_posts:?}",
            period * 3
        );
    }
    let tail =
        ready_at.saturating_duration_since(held_posts.last().expect("held posts").arrived_at);
    assert!(
        tail < period * 3,
        "no report in the last {tail:?} of the hold; posts={held_posts:?}"
    );

    drop(router);
    assert!(reporter.is_stopped());
}

// ===========================================================================
// Test 4: Two services, one busy and one idle
// ===========================================================================

#[test]
fn two_services_only_busy_service_is_reported() {
    let period = Duration::from_millis(120);
    let mut req_guard: JoinGuard<(u16, String)> = JoinGuard(None);
    let backend = GatedBackend::start("busy-ok", false);
    let backend_addr = backend.addr();
    let recorder = Arc::new(WakeRecorder::new());
    let rec_bg = Arc::clone(&recorder);

    let api = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => MockHttpResponse::json(
                200,
                "OK",
                lookup_pool_json(
                    "busy.apps.rvisor.test",
                    "svc-busy",
                    4,
                    1,
                    None,
                    Some(("job-000g000000000004", backend_addr)),
                ),
            ),
            ("POST", "/v1/internal/ingress/wakeup") => {
                rec_bg.record_raw(&req.body);
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, 1)
            }
            _ => MockHttpResponse::api_error(
                404,
                "Not Found",
                "not_found",
                DEFAULT_DIRECTORY_EPOCH,
                1,
            ),
        }
    }));

    let api_cfg = ApiClientConfig::new(api.addr());
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        api_cfg.clone(),
    )));

    let busy_pool = Arc::new(ServicePool::new(
        "svc-busy".into(),
        4,
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    busy_pool.add_replica(JobId::new(1, 4), backend_addr);
    dir.adopt_service_pool(Arc::clone(&busy_pool))
        .expect("adopt busy pool");

    let idle_pool = Arc::new(ServicePool::new(
        "svc-idle".into(),
        4,
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    idle_pool.add_replica(JobId::new(1, 5), backend_addr);
    dir.adopt_service_pool(Arc::clone(&idle_pool))
        .expect("adopt idle pool");

    let reporter = Arc::new(
        LoadReporter::start(
            LoadReporterConfig::new(api_cfg).with_period(period),
            &dir,
            None,
        )
        .expect("start reporter"),
    );

    let router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: "svc-busy".into(),
            tenant_id: 4,
            worker_threads: 2,
            auth: ServiceAuthConfig::Public,
            service_hosts: Some(Arc::clone(&dir) as Arc<dyn IngressDirectory>),
            load_reporter: Some(Arc::clone(&reporter)),
            ..ServiceRouterConfig::default()
        },
        Arc::clone(&busy_pool),
    )
    .expect("start router");
    let router_addr = router.local_addr();

    req_guard.0 = Some(thread::spawn(move || {
        http_get(router_addr, "busy.apps.rvisor.test")
    }));
    backend.wait_entered(1, Duration::from_secs(5));

    let seen = recorder.wait_until(
        Duration::from_secs(5),
        "at least 4 reports for busy service",
        |entries| entries.len() >= 4,
    );
    assert!(seen.iter().all(|e| e.service_id == "svc-busy"));
    assert_eq!(recorder.count_for("svc-idle"), 0);

    backend.release();
    let (code, body) = req_guard.join();
    assert_eq!((code, body.as_str()), (200, "busy-ok"));

    drop(router);
    assert!(reporter.is_stopped());
}

// ===========================================================================
// Test 5: API failing (500, then stops accepting, then recovers) + 404 quiet + 1 log/streak
// ===========================================================================

#[test]
fn api_failures_do_not_affect_requests_rate_limit_logs_and_resume_on_recovery() {
    let period = Duration::from_millis(100);
    let mut warm_req: JoinGuard<(u16, String)> = JoinGuard(None);
    let mut cold_req: JoinGuard<(u16, String)> = JoinGuard(None);
    let warm_backend = GatedBackend::start("warm-survived", false);
    let warm_addr = warm_backend.addr();
    let cold_backend = GatedBackend::start("cold-survived", true);
    let cold_addr = cold_backend.addr();

    let recorder = Arc::new(WakeRecorder::new());
    let hub = Arc::new(VersionHub::new(1));
    let _hub_guard = ShutdownHubOnDrop(Arc::clone(&hub));
    let cold_ready = Arc::new(AtomicBool::new(false));
    // 0 = normal (202 for active services, 404 for svc-gone), 1 = 500 on wakeup
    let wake_mode = Arc::new(AtomicU8::new(0));

    let rec_bg = Arc::clone(&recorder);
    let hub_bg = Arc::clone(&hub);
    let cold_ready_bg = Arc::clone(&cold_ready);
    let wake_mode_bg = Arc::clone(&wake_mode);

    let api = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                let ver = hub_bg.version();
                if host == "warm-fail.apps.rvisor.test" {
                    MockHttpResponse::json(
                        200,
                        "OK",
                        lookup_pool_json(
                            "warm-fail.apps.rvisor.test",
                            "svc-warm-fail",
                            5,
                            ver,
                            None,
                            Some(("job-000g00000000001j", warm_addr)),
                        ),
                    )
                } else if host == "cold-fail.apps.rvisor.test" {
                    let rep = cold_ready_bg
                        .load(Ordering::Acquire)
                        .then_some(("job-000g00000000001k", cold_addr));
                    MockHttpResponse::json(
                        200,
                        "OK",
                        lookup_pool_json(
                            "cold-fail.apps.rvisor.test",
                            "svc-cold-fail",
                            5,
                            ver,
                            Some(10_000),
                            rep,
                        ),
                    )
                } else {
                    MockHttpResponse::api_error(
                        404,
                        "Not Found",
                        "not_found",
                        DEFAULT_DIRECTORY_EPOCH,
                        ver,
                    )
                }
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                let parsed = rec_bg.record_raw(&req.body);
                let ver = hub_bg.version();
                if parsed.service_id == "svc-gone" {
                    return MockHttpResponse::api_error(
                        404,
                        "Not Found",
                        "service_not_found",
                        DEFAULT_DIRECTORY_EPOCH,
                        ver,
                    );
                }
                if wake_mode_bg.load(Ordering::Acquire) == 1 {
                    return MockHttpResponse::api_error(
                        500,
                        "Internal Server Error",
                        "internal_error",
                        DEFAULT_DIRECTORY_EPOCH,
                        ver,
                    );
                }
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let timeout_ms = req
                    .query_param("timeout_ms")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(1_500)
                    .min(1_500);
                let ver = hub_bg.wait_after(after, Duration::from_millis(timeout_ms));
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            _ => MockHttpResponse::api_error(
                404,
                "Not Found",
                "not_found",
                DEFAULT_DIRECTORY_EPOCH,
                hub_bg.version(),
            ),
        }
    }));

    let api_cfg = ApiClientConfig::new(api.addr())
        .with_timeouts(Duration::from_millis(500), Duration::from_millis(500));
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        api_cfg.clone(),
    )));

    let warm_pool = Arc::new(ServicePool::new(
        "svc-warm-fail".into(),
        5,
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    warm_pool.add_replica(JobId::new(1, 50), warm_addr);
    dir.adopt_service_pool(Arc::clone(&warm_pool))
        .expect("adopt warm pool");

    let cold_pool = Arc::new(ServicePool::new(
        "svc-cold-fail".into(),
        5,
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    dir.adopt_service_pool(Arc::clone(&cold_pool))
        .expect("adopt cold pool");

    let gone_pool = Arc::new(ServicePool::new(
        "svc-gone".into(),
        5,
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    gone_pool.add_replica(JobId::new(1, 52), warm_addr);
    dir.adopt_service_pool(Arc::clone(&gone_pool))
        .expect("adopt gone pool");

    let api_wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg.clone(), Arc::clone(&dir)));
    let wakeup: Arc<dyn ReplicaWakeup> = Arc::clone(&api_wakeup) as Arc<dyn ReplicaWakeup>;
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            ..ScaleFromZeroConfig::with_load_reporter()
        },
        Arc::clone(&wakeup),
    ));
    api_wakeup.attach_coordinator(Arc::clone(&coord));

    let reporter = Arc::new(
        LoadReporter::start(
            LoadReporterConfig::new(api_cfg).with_period(period),
            &dir,
            Some(&coord),
        )
        .expect("start reporter"),
    );

    let warm_router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: "svc-warm-fail".into(),
            tenant_id: 5,
            worker_threads: 2,
            auth: ServiceAuthConfig::Public,
            service_hosts: Some(Arc::clone(&dir) as Arc<dyn IngressDirectory>),
            ..ServiceRouterConfig::default()
        },
        Arc::clone(&warm_pool),
    )
    .expect("start warm router");
    let warm_router_addr = warm_router.local_addr();

    let cold_router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: "svc-cold-fail".into(),
            tenant_id: 5,
            worker_threads: 2,
            auth: ServiceAuthConfig::Public,
            service_hosts: Some(Arc::clone(&dir) as Arc<dyn IngressDirectory>),
            scale_from_zero: Some((Arc::clone(&coord), Arc::clone(&wakeup))),
            load_reporter: Some(Arc::clone(&reporter)),
            ..ServiceRouterConfig::default()
        },
        Arc::clone(&cold_pool),
    )
    .expect("start cold router");
    let cold_router_addr = cold_router.local_addr();

    // Hold one lease on svc-gone to prove 404 is counted as failed without logging.
    let ctx = RequestContext::from_client_addr("127.0.0.1:41000".parse().unwrap());
    let gone_lease = gone_pool
        .acquire_replica(&ctx)
        .expect("select gone replica");

    warm_req.0 = Some(thread::spawn(move || {
        http_get(warm_router_addr, "warm-fail.apps.rvisor.test")
    }));
    cold_req.0 = Some(thread::spawn(move || {
        http_get(cold_router_addr, "cold-fail.apps.rvisor.test")
    }));

    warm_backend.wait_entered(1, Duration::from_secs(5));
    wait_until(
        Duration::from_secs(5),
        "cold held, warm in-flight, 202 reports sent and 404 counted quietly",
        || {
            coord.held_count("svc-cold-fail") == 1
                && warm_pool.total_in_flight() == 1
                && reporter.reports_sent() >= 2
                && reporter.reports_failed() >= 1
        },
    );
    assert_eq!(
        reporter.error_logs_emitted(),
        0,
        "404 responses must not emit error log lines"
    );
    assert!(!reporter.is_in_failure_streak("svc-gone"));

    // Release svc-gone so only the 2 real services participate in the 500 -> stop-accepting streak.
    drop(gone_lease);

    // Phase 1: API returns 500 across multiple periods.
    wake_mode.store(1, Ordering::Release);
    let failed_before_500 = reporter.reports_failed();
    wait_until(
        Duration::from_secs(5),
        "at least 6 500-failures across multiple periods",
        || reporter.reports_failed() >= failed_before_500 + 6,
    );
    assert_eq!(
        reporter.error_logs_emitted(),
        2,
        "expected exactly one log line per failing service across multiple 500s"
    );
    assert!(reporter.is_in_failure_streak("svc-cold-fail"));
    assert!(reporter.is_in_failure_streak("svc-warm-fail"));
    assert_eq!(coord.held_count("svc-cold-fail"), 1);
    assert_eq!(warm_pool.total_in_flight(), 1);

    // Phase 2: API stops accepting connections (continues the same failure streak).
    api.set_refuse_connections(true);
    let failed_before_refuse = reporter.reports_failed();
    wait_until(
        Duration::from_secs(5),
        "additional transport failures while API refuses connections",
        || reporter.reports_failed() >= failed_before_refuse + 4,
    );
    assert_eq!(
        reporter.error_logs_emitted(),
        2,
        "continuing the same failure streak must not emit additional log lines"
    );
    assert_eq!(coord.held_count("svc-cold-fail"), 1);
    assert_eq!(warm_pool.total_in_flight(), 1);

    // Phase 3: API recovers; reports resume and failure streaks clear.
    wake_mode.store(0, Ordering::Release);
    api.set_refuse_connections(false);
    let sent_before_recover = reporter.reports_sent();
    wait_until(
        Duration::from_secs(5),
        "reports to resume and streaks to clear after recovery",
        || {
            reporter.reports_sent() >= sent_before_recover + 4
                && !reporter.is_in_failure_streak("svc-cold-fail")
                && !reporter.is_in_failure_streak("svc-warm-fail")
        },
    );

    // Phase 4: A new failure streak logs once more per service (proving recovery reset the latch).
    wake_mode.store(1, Ordering::Release);
    let failed_before_streak2 = reporter.reports_failed();
    wait_until(
        Duration::from_secs(5),
        "second failure streak across both services",
        || {
            reporter.reports_failed() >= failed_before_streak2 + 4
                && reporter.is_in_failure_streak("svc-cold-fail")
                && reporter.is_in_failure_streak("svc-warm-fail")
        },
    );
    assert_eq!(
        reporter.error_logs_emitted(),
        4,
        "a new failure streak after recovery must emit one new log line per service"
    );
    wake_mode.store(0, Ordering::Release);

    // Both requests were unaffected by all API failures and complete cleanly once unblocked.
    cold_ready.store(true, Ordering::Release);
    hub.set_version(2);
    warm_backend.release();

    let (warm_code, warm_body) = warm_req.join();
    let (cold_code, cold_body) = cold_req.join();
    assert_eq!((warm_code, warm_body.as_str()), (200, "warm-survived"));
    assert_eq!((cold_code, cold_body.as_str()), (200, "cold-survived"));

    drop(cold_router);
    drop(warm_router);
    assert!(reporter.is_stopped());
}

// ===========================================================================
// Test 6: Slow API with three busy services (round-robin, no starvation, fast proxied requests)
// ===========================================================================

#[test]
fn slow_api_round_robins_without_starvation_or_delaying_requests() {
    let period = Duration::from_millis(150);
    let api_delay = Duration::from_millis(250); // longer than period, shorter than io_timeout

    let fast_backend = GatedBackend::start("fast-ok", true);
    let fast_addr = fast_backend.addr();
    let recorder = Arc::new(WakeRecorder::new());
    let stop_gate = Arc::new(Gate::closed());
    let _stop_guard = OpenGateOnDrop(Arc::clone(&stop_gate));
    let slow_entered = Arc::new(AtomicUsize::new(0));

    let rec_bg = Arc::clone(&recorder);
    let stop_bg = Arc::clone(&stop_gate);
    let entered_bg = Arc::clone(&slow_entered);

    let api = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => MockHttpResponse::json(
                200,
                "OK",
                lookup_pool_json(
                    "rr-a.apps.rvisor.test",
                    "svc-rr-a",
                    6,
                    1,
                    None,
                    Some(("job-000g00000000001w", fast_addr)),
                ),
            ),
            ("POST", "/v1/internal/ingress/wakeup") => {
                entered_bg.fetch_add(1, Ordering::AcqRel);
                rec_bg.record_raw(&req.body);
                stop_bg.wait_delay(api_delay);
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, 1)
            }
            _ => MockHttpResponse::api_error(
                404,
                "Not Found",
                "not_found",
                DEFAULT_DIRECTORY_EPOCH,
                1,
            ),
        }
    }));

    let api_cfg = ApiClientConfig::new(api.addr())
        .with_timeouts(Duration::from_secs(2), Duration::from_secs(2));
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        api_cfg.clone(),
    )));

    let ctx = RequestContext::from_client_addr("127.0.0.1:42000".parse().unwrap());
    let mut pools = Vec::new();
    let mut leases = Vec::new();
    for (idx, svc_id) in ["svc-rr-a", "svc-rr-b", "svc-rr-c"].iter().enumerate() {
        let pool = Arc::new(ServicePool::new(
            (*svc_id).to_owned(),
            6,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        pool.add_replica(JobId::new(1, 60 + idx as u64), fast_addr);
        dir.adopt_service_pool(Arc::clone(&pool))
            .expect("adopt rr pool");
        let lease = pool.acquire_replica(&ctx).expect("hold lease");
        pools.push(pool);
        leases.push(lease);
    }

    let reporter = Arc::new(
        LoadReporter::start(
            LoadReporterConfig::new(api_cfg).with_period(period),
            &dir,
            None,
        )
        .expect("start reporter"),
    );

    let router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: "svc-rr-a".into(),
            tenant_id: 6,
            worker_threads: 2,
            auth: ServiceAuthConfig::Public,
            service_hosts: Some(Arc::clone(&dir) as Arc<dyn IngressDirectory>),
            load_reporter: Some(Arc::clone(&reporter)),
            ..ServiceRouterConfig::default()
        },
        Arc::clone(&pools[0]),
    )
    .expect("start router");
    let router_addr = router.local_addr();

    // Warm the lookup cache once so measured request latency tests pure proxying during slow posts.
    let (code, body) = http_get(router_addr, "rr-a.apps.rvisor.test");
    assert_eq!((code, body.as_str()), (200, "fast-ok"));

    // Wait until the first slow wake POST is actively blocking on the reporter thread.
    wait_until(
        Duration::from_secs(5),
        "first slow wake POST to enter mock API",
        || slow_entered.load(Ordering::Acquire) >= 1,
    );

    // Measure 10 proxied requests while slow wake passes are running; none may be delayed by api_delay.
    let mut max_latency = Duration::ZERO;
    for _ in 0..10 {
        let t0 = Instant::now();
        let (c, b) = http_get(router_addr, "rr-a.apps.rvisor.test");
        let lat = t0.elapsed();
        assert_eq!((c, b.as_str()), (200, "fast-ok"));
        max_latency = max_latency.max(lat);
    }
    assert!(
        max_latency < api_delay,
        "proxied request latency ({max_latency:?}) must stay below slow API delay ({api_delay:?})"
    );

    // All three busy services must be reported at least twice each in round-robin order.
    let seen = recorder.wait_until(
        Duration::from_secs(5),
        "all 3 services reported at least twice each",
        |entries| {
            entries
                .iter()
                .filter(|e| e.service_id == "svc-rr-a")
                .count()
                >= 2
                && entries
                    .iter()
                    .filter(|e| e.service_id == "svc-rr-b")
                    .count()
                    >= 2
                && entries
                    .iter()
                    .filter(|e| e.service_id == "svc-rr-c")
                    .count()
                    >= 2
        },
    );
    let first_six: Vec<&str> = seen.iter().take(6).map(|e| e.service_id.as_str()).collect();
    assert_eq!(
        first_six,
        vec![
            "svc-rr-a", "svc-rr-b", "svc-rr-c", "svc-rr-a", "svc-rr-b", "svc-rr-c"
        ],
        "slow passes must round-robin across services without starvation"
    );

    drop(leases);
    drop(router);
    assert!(reporter.is_stopped());
}

// ===========================================================================
// Test 7: Shutdown (dropping router stops reporter, aborts in-flight POST, leaves no cycle)
// ===========================================================================

#[test]
fn dropping_router_stops_reporter_aborts_in_flight_post_and_leaves_no_cycle() {
    let period = Duration::from_millis(100);
    let io_timeout = Duration::from_millis(800);

    let recorder = Arc::new(WakeRecorder::new());
    let hang_gate = Arc::new(Gate::closed());
    let _hang_guard = OpenGateOnDrop(Arc::clone(&hang_gate));
    let in_flight_gate = Arc::new(Gate::closed());

    let rec_bg = Arc::clone(&recorder);
    let hang_bg = Arc::clone(&hang_gate);
    let inflight_bg = Arc::clone(&in_flight_gate);

    let api = MockApiServer::start(Arc::new(move |req| {
        if req.method == "POST" && req.path == "/v1/internal/ingress/wakeup" {
            rec_bg.record_raw(&req.body);
            inflight_bg.open();
            hang_bg.wait(Duration::from_secs(10));
            return MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, 1);
        }
        MockHttpResponse::api_error(404, "Not Found", "not_found", DEFAULT_DIRECTORY_EPOCH, 1)
    }));

    let api_cfg = ApiClientConfig::new(api.addr()).with_timeouts(io_timeout, io_timeout);
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        api_cfg.clone(),
    )));
    let pool = Arc::new(ServicePool::new(
        "svc-shutdown".into(),
        7,
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    pool.add_replica(JobId::new(1, 70), "127.0.0.1:43070".parse().unwrap());
    dir.adopt_service_pool(Arc::clone(&pool))
        .expect("adopt shutdown pool");

    let api_wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg.clone(), Arc::clone(&dir)));
    let wakeup: Arc<dyn ReplicaWakeup> = Arc::clone(&api_wakeup) as Arc<dyn ReplicaWakeup>;
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig::with_load_reporter(),
        Arc::clone(&wakeup),
    ));
    api_wakeup.attach_coordinator(Arc::clone(&coord));

    let reporter = Arc::new(
        LoadReporter::start(
            LoadReporterConfig::new(api_cfg).with_period(period),
            &dir,
            Some(&coord),
        )
        .expect("start reporter"),
    );

    let ctx = RequestContext::from_client_addr("127.0.0.1:43000".parse().unwrap());
    let _lease = pool.acquire_replica(&ctx).expect("hold lease");

    let router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: "svc-shutdown".into(),
            tenant_id: 7,
            worker_threads: 1,
            auth: ServiceAuthConfig::Public,
            service_hosts: Some(Arc::clone(&dir) as Arc<dyn IngressDirectory>),
            scale_from_zero: Some((Arc::clone(&coord), Arc::clone(&wakeup))),
            load_reporter: Some(Arc::clone(&reporter)),
            ..ServiceRouterConfig::default()
        },
        Arc::clone(&pool),
    )
    .expect("start router");

    // Keep only Weak handles to dir and coord so we prove no reference cycle keeps them alive.
    let weak_dir = Arc::downgrade(&dir);
    let weak_coord = Arc::downgrade(&coord);
    drop(dir);
    drop(api_wakeup);
    drop(wakeup);
    drop(coord);

    // Wait until a load-report POST is genuinely hung in flight at the mock API.
    assert!(
        in_flight_gate.wait(Duration::from_secs(5)),
        "timed out waiting for in-flight load report"
    );

    let drop_start = Instant::now();
    drop(router);
    let drop_elapsed = drop_start.elapsed();

    assert!(
        drop_elapsed <= io_timeout,
        "dropping router took {drop_elapsed:?}, exceeding io_timeout {io_timeout:?}"
    );
    assert!(
        reporter.is_stopped(),
        "reporter thread must be joined when router drops"
    );
    assert!(
        weak_dir.upgrade().is_none(),
        "ApiIngressDirectory leaked after router drop (reference cycle?)"
    );
    assert!(
        weak_coord.upgrade().is_none(),
        "ScaleFromZeroCoordinator leaked after router drop (reference cycle?)"
    );

    // Release the hung mock handler and verify zero reports arrive afterwards.
    hang_gate.open();
    let count_after_drop = recorder.len();
    recorder.assert_quiet_for(
        count_after_drop,
        period * 3,
        "no load report may arrive after router shutdown",
    );

    // Also verify dropping a standalone LoadReporter directly stops and joins its thread cleanly.
    let dir2 = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        ApiClientConfig::new(api.addr()).with_timeouts(io_timeout, io_timeout),
    )));
    let pool2 = Arc::new(ServicePool::new(
        "svc-standalone-drop".into(),
        7,
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    pool2.add_replica(JobId::new(1, 71), "127.0.0.1:43071".parse().unwrap());
    dir2.adopt_service_pool(Arc::clone(&pool2))
        .expect("adopt standalone pool");
    let _lease2 = pool2.acquire_replica(&ctx).expect("hold standalone lease");
    let standalone = LoadReporter::start(
        LoadReporterConfig::new(
            ApiClientConfig::new(api.addr()).with_timeouts(io_timeout, io_timeout),
        )
        .with_period(period),
        &dir2,
        None,
    )
    .expect("start standalone reporter");
    recorder.wait_until(
        Duration::from_secs(5),
        "standalone reporter to send at least one report",
        |entries| {
            entries
                .iter()
                .any(|e| e.service_id == "svc-standalone-drop")
        },
    );
    let drop2_start = Instant::now();
    drop(standalone);
    assert!(
        drop2_start.elapsed() <= io_timeout,
        "dropping standalone reporter took {:?}",
        drop2_start.elapsed()
    );
    let count_after_standalone = recorder.len();
    recorder.assert_quiet_for(
        count_after_standalone,
        period * 3,
        "no load report may arrive after standalone reporter drop",
    );
}

// ===========================================================================
// Bonus: `wakeup_service` shares the body builder and reports live `in_flight`
// ===========================================================================

#[test]
fn wakeup_service_includes_live_in_flight_count() {
    let recorder = Arc::new(WakeRecorder::new());
    let rec_bg = Arc::clone(&recorder);

    let api = MockApiServer::start(Arc::new(move |req| {
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/v1/internal/ingress/wakeup");
        rec_bg.record_raw(&req.body);
        MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, 9)
    }));

    let api_cfg = ApiClientConfig::new(api.addr());
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        api_cfg.clone(),
    )));
    let pool = Arc::new(ServicePool::new(
        "svc-wake-inflight".into(),
        8,
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    pool.add_replica(JobId::new(1, 80), "127.0.0.1:43080".parse().unwrap());
    dir.adopt_service_pool(Arc::clone(&pool))
        .expect("adopt pool");

    let ctx = RequestContext::from_client_addr("127.0.0.1:43001".parse().unwrap());
    let _lease1 = pool.acquire_replica(&ctx).expect("lease 1");
    let _lease2 = pool.acquire_replica(&ctx).expect("lease 2");
    assert_eq!(pool.total_in_flight(), 2);

    let wakeup = ApiReplicaWakeup::new(api_cfg, dir);
    let ver = wakeup
        .wakeup_service(
            "svc-wake-inflight",
            WakeDemand {
                queued: 3,
                wait: Duration::from_secs(5),
            },
        )
        .expect("wakeup_service");
    assert_eq!(ver, 9);

    let recorded = recorder.snapshot();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].service_id, "svc-wake-inflight");
    assert_eq!(recorded[0].queued, 3);
    assert_eq!(recorded[0].in_flight, 2);
    assert_eq!(recorded[0].timeout_ms, 5_000);
    assert!(!recorded[0].wait);
}

#[test]
fn start_refuses_a_period_of_zero_or_above_twenty_seconds() {
    let api_cfg = ApiClientConfig::new("127.0.0.1:9".parse().unwrap());
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        api_cfg.clone(),
    )));
    for bad in [Duration::ZERO, Duration::from_millis(20_001)] {
        let err = LoadReporter::start(
            LoadReporterConfig::new(api_cfg.clone()).with_period(bad),
            &dir,
            None,
        )
        .err()
        .expect("refused");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{bad:?}");
    }
    let reporter = LoadReporter::start(
        LoadReporterConfig::new(api_cfg).with_period(Duration::from_secs(20)),
        &dir,
        None,
    )
    .expect("20 s is allowed");
    reporter.stop();
    assert!(reporter.is_stopped());
}
