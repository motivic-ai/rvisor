#![forbid(unsafe_code)]

//! End-to-end held-request wake latency benchmark for Issue #2891 (Wave 3A D3b):
//! immediate ready-member activation (pushed via `MemberPushReceiver` and inline on
//! `POST /internal/v1/sandboxes/<job_id>/resume`) vs the 1,000 ms `tunnel_watcher`
//! polling baseline (`DirectoryVersionWatcher`).
//!
//! Run with:
//! `cargo bench -p rvisor-infra-edge --bench auto_resume_wake_bench`

use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1 as h1_client;
use hyper::server::conn::http1 as h1_server;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use rvisor_infra_edge::api_client::{
    ApiClientConfig, ApiIngressDirectory, ApiIngressDirectoryConfig, ApiReplicaWakeup,
    INGRESS_ACTIVATE_PATH, MemberPushReceiver, MemberPushReceiverConfig,
};
use rvisor_infra_edge::proxy_tier::{
    BalancingPolicy, IngressDirectory, ReplicaWakeup, ScaleFromZeroConfig,
    ScaleFromZeroCoordinator, ServicePool,
};
use rvisor_infra_edge::service_router::{ServiceAuthConfig, ServiceRouter, ServiceRouterConfig};
use rvisor_protocol::JobId;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const TEST_EPOCH_HEX: &str = "0123456789abcdef";
const TENANT_ID: u64 = 42;
const SCOPED_ROUTER_TOKEN: &str = "rvrt_bench_scoped_router_token_01";
const PUSH_BEARER_TOKEN: &str = "rvrt_bench_push_activate_token_01";

const TRIALS: usize = 3;
const FAST_CYCLES_PER_TRIAL: usize = 30;
const POLL_CYCLES_PER_TRIAL: usize = 3;
const TUNNEL_WATCHER_LAG: Duration = Duration::from_millis(1_000);

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum BenchMode {
    PushActivate,
    InlineResume,
    Polling1000ms,
}

impl BenchMode {
    fn label(self) -> &'static str {
        match self {
            Self::PushActivate => "pushed_activate (POST /internal/v1/ingress/activate)",
            Self::InlineResume => "inline_resume   (ready_member on /resume 202)",
            Self::Polling1000ms => "polling_1000ms  (tunnel_watcher 1000ms lag baseline)",
        }
    }

    fn cycles_per_trial(self) -> usize {
        match self {
            Self::PushActivate | Self::InlineResume => FAST_CYCLES_PER_TRIAL,
            Self::Polling1000ms => POLL_CYCLES_PER_TRIAL,
        }
    }
}

struct StubBackend {
    addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
}

impl Drop for StubBackend {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl StubBackend {
    async fn spawn() -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        tokio::spawn(async move {
            loop {
                let accepted =
                    tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
                if *shutdown_rx.borrow() {
                    break;
                }
                let Ok(Ok((stream, _))) = accepted else {
                    continue;
                };
                let _ = stream.set_nodelay(true);
                tokio::spawn(async move {
                    let svc = service_fn(|_req: Request<Incoming>| async {
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"ok"))))
                    });
                    let _ = h1_server::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        Ok(Self { addr, shutdown_tx })
    }
}

struct MockApiState {
    mode: BenchMode,
    host: String,
    service_id: String,
    job_id: JobId,
    backend_addr: SocketAddr,
    push_addr: OnceLock<SocketAddr>,
    running: AtomicBool,
    version_tx: watch::Sender<u64>,
    next_push_version: AtomicU64,
    resume_calls: AtomicUsize,
    auth_verified_calls: AtomicUsize,
}

impl MockApiState {
    fn current_version(&self) -> u64 {
        *self.version_tx.borrow()
    }

    fn set_running(&self, running: bool) -> u64 {
        self.running.store(running, Ordering::Release);
        let mut next = 0;
        self.version_tx.send_modify(|v| {
            *v += 1;
            next = *v;
        });
        next
    }
}

struct MockBenchApi {
    addr: SocketAddr,
    state: Arc<MockApiState>,
    shutdown_tx: watch::Sender<bool>,
}

impl Drop for MockBenchApi {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl MockBenchApi {
    async fn spawn(
        mode: BenchMode,
        host: &str,
        service_id: &str,
        job_id: JobId,
        backend_addr: SocketAddr,
    ) -> io::Result<Self> {
        let (version_tx, _) = watch::channel(1u64);
        let state = Arc::new(MockApiState {
            mode,
            host: host.to_owned(),
            service_id: service_id.to_owned(),
            job_id,
            backend_addr,
            push_addr: OnceLock::new(),
            running: AtomicBool::new(false),
            version_tx,
            next_push_version: AtomicU64::new(10),
            resume_calls: AtomicUsize::new(0),
            auth_verified_calls: AtomicUsize::new(0),
        });

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let st_bg = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                let accepted =
                    tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
                if *shutdown_rx.borrow() {
                    break;
                }
                let Ok(Ok((stream, _))) = accepted else {
                    continue;
                };
                let _ = stream.set_nodelay(true);
                let st_conn = Arc::clone(&st_bg);
                let sd_conn = shutdown_rx.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let st = Arc::clone(&st_conn);
                        let sd = sd_conn.clone();
                        async move {
                            let method = req.method().as_str().to_owned();
                            let path = req.uri().path().to_owned();
                            let query = req.uri().query().unwrap_or("").to_owned();
                            let auth = req
                                .headers()
                                .get(header::AUTHORIZATION)
                                .and_then(|v| v.to_str().ok())
                                .map(ToOwned::to_owned);
                            let body = req
                                .into_body()
                                .collect()
                                .await
                                .map(|c| c.to_bytes())
                                .unwrap_or_default();

                            if method == "GET" && path == "/internal/v1/ingress/lookup" {
                                let ver = st.current_version();
                                let replicas = if st.running.load(Ordering::Acquire) {
                                    format!(
                                        r#"[{{"job_id":"{}","endpoint":"{}","state":"ready"}}]"#,
                                        st.job_id, st.backend_addr
                                    )
                                } else {
                                    "[]".to_owned()
                                };
                                let json = format!(
                                    r#"{{"routable":true,"hostname":"{}","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":{ver},"tenant_id":{TENANT_ID},"domain_kind":"platform_wildcard","exposure_mode":"shared_proxy","ownership_state":"platform_wildcard","target":{{"kind":"replica_pool","service_id":"{}","balancing_policy":"round_robin","scale_from_zero":false,"hold_timeout_ms":10000,"owner_job_id":"{}","auto_resume":true,"replicas":{replicas}}}}}"#,
                                    st.host, st.service_id, st.job_id
                                );
                                return Ok::<_, Infallible>(json_response(StatusCode::OK, json));
                            }

                            if method == "GET" && path == "/internal/v1/ingress/version" {
                                let after = parse_query_u64(&query, "after").unwrap_or(0);
                                let timeout_ms = parse_query_u64(&query, "timeout_ms")
                                    .unwrap_or(1_000)
                                    .min(5_000);
                                let mut rx = st.version_tx.subscribe();
                                let deadline =
                                    tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
                                loop {
                                    let cur = *rx.borrow_and_update();
                                    if cur > after || *sd.borrow() {
                                        break;
                                    }
                                    let now = tokio::time::Instant::now();
                                    if now >= deadline {
                                        break;
                                    }
                                    let slice = deadline
                                        .saturating_duration_since(now)
                                        .min(Duration::from_millis(25));
                                    if let Ok(Err(_)) =
                                        tokio::time::timeout(slice, rx.changed()).await
                                    {
                                        break;
                                    }
                                }
                                let ver = st.current_version();
                                let json = format!(
                                    r#"{{"directory_epoch":"{TEST_EPOCH_HEX}","directory_version":{ver}}}"#
                                );
                                return Ok::<_, Infallible>(json_response(StatusCode::OK, json));
                            }

                            if method == "POST"
                                && path == format!("/internal/v1/sandboxes/{}/resume", st.job_id)
                            {
                                st.resume_calls.fetch_add(1, Ordering::AcqRel);
                                let body_str = String::from_utf8_lossy(&body);
                                let expected_auth = format!("Bearer {SCOPED_ROUTER_TOKEN}");
                                if auth.as_deref() == Some(expected_auth.as_str())
                                    && body_str.contains(&st.service_id)
                                {
                                    st.auth_verified_calls.fetch_add(1, Ordering::AcqRel);
                                }
                                let ver = st.current_version();
                                match st.mode {
                                    BenchMode::PushActivate => {
                                        let push_addr = *st
                                            .push_addr
                                            .get()
                                            .expect("push_addr set in PushActivate");
                                        let service_id = st.service_id.clone();
                                        let job_id = st.job_id;
                                        let backend_addr = st.backend_addr;
                                        let push_ver =
                                            st.next_push_version.fetch_add(1, Ordering::AcqRel);
                                        tokio::spawn(async move {
                                            let payload = format!(
                                                r#"{{"service_id":"{service_id}","job_id":"{job_id}","endpoint":"{backend_addr}","tenant_id":{TENANT_ID},"directory_epoch":"{TEST_EPOCH_HEX}","directory_version":{push_ver}}}"#
                                            );
                                            let _ = send_push(push_addr, payload).await;
                                        });
                                        let json = format!(
                                            r#"{{"state":"starting","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":{ver}}}"#
                                        );
                                        return Ok::<_, Infallible>(json_response(
                                            StatusCode::ACCEPTED,
                                            json,
                                        ));
                                    }
                                    BenchMode::InlineResume => {
                                        let push_ver =
                                            st.next_push_version.fetch_add(1, Ordering::AcqRel);
                                        let json = format!(
                                            r#"{{"state":"running","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":{push_ver},"ready_member":{{"service_id":"{}","job_id":"{}","endpoint":"{}","tenant_id":{TENANT_ID}}}}}"#,
                                            st.service_id, st.job_id, st.backend_addr
                                        );
                                        return Ok::<_, Infallible>(json_response(
                                            StatusCode::ACCEPTED,
                                            json,
                                        ));
                                    }
                                    BenchMode::Polling1000ms => {
                                        let st_bg = Arc::clone(&st);
                                        tokio::spawn(async move {
                                            tokio::time::sleep(TUNNEL_WATCHER_LAG).await;
                                            st_bg.set_running(true);
                                        });
                                        let json = format!(
                                            r#"{{"state":"starting","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":{ver}}}"#
                                        );
                                        return Ok::<_, Infallible>(json_response(
                                            StatusCode::ACCEPTED,
                                            json,
                                        ));
                                    }
                                }
                            }

                            Ok::<_, Infallible>(json_response(
                                StatusCode::NOT_FOUND,
                                r#"{"error":"not_found"}"#.to_owned(),
                            ))
                        }
                    });
                    let _ = h1_server::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        Ok(Self {
            addr,
            state,
            shutdown_tx,
        })
    }

    fn set_push_addr(&self, addr: SocketAddr) {
        let _ = self.state.push_addr.set(addr);
    }

    fn set_running(&self, running: bool) -> u64 {
        self.state.set_running(running)
    }

    fn resume_calls(&self) -> usize {
        self.state.resume_calls.load(Ordering::Acquire)
    }

    fn auth_verified_calls(&self) -> usize {
        self.state.auth_verified_calls.load(Ordering::Acquire)
    }
}

fn json_response(status: StatusCode, body: String) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}

fn parse_query_u64(query: &str, key: &str) -> Option<u64> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return v.parse::<u64>().ok();
        }
    }
    None
}

async fn send_push(addr: SocketAddr, body: String) -> io::Result<StatusCode> {
    let stream = TcpStream::connect(addr).await?;
    let _ = stream.set_nodelay(true);
    let (mut sender, conn) = h1_client::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| io::Error::other(e.to_string()))?;
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });
    sender
        .ready()
        .await
        .map_err(|e| io::Error::other(e.to_string()))?;
    let req = Request::builder()
        .method("POST")
        .uri(INGRESS_ACTIVATE_PATH)
        .header(header::HOST, "127.0.0.1")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {PUSH_BEARER_TOKEN}"))
        .body(Full::new(Bytes::from(body)))
        .unwrap();
    let resp = sender
        .send_request(req)
        .await
        .map_err(|e| io::Error::other(e.to_string()))?;
    let status = resp.status();
    let _ = resp.into_body().collect().await;
    drop(sender);
    conn_task.abort();
    Ok(status)
}

async fn send_request(addr: SocketAddr, host: &str, path: &str) -> StatusCode {
    let stream = TcpStream::connect(addr).await.expect("connect router");
    let _ = stream.set_nodelay(true);
    let (mut sender, conn) = h1_client::handshake(TokioIo::new(stream))
        .await
        .expect("h1 handshake");
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });
    sender.ready().await.expect("sender ready");
    let req = Request::builder()
        .uri(path)
        .header(header::HOST, host)
        .body(Full::new(Bytes::new()))
        .unwrap();
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let _ = resp.into_body().collect().await;
    drop(sender);
    conn_task.abort();
    status
}

async fn wait_router_idle(router: &ServiceRouter, coord: &ScaleFromZeroCoordinator) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let sig = router.signals();
        if sig.held_requests == 0
            && sig.in_flight_requests == 0
            && coord.hold_stats().global_held_conns == 0
        {
            return;
        }
        assert!(Instant::now() < deadline, "router did not become idle");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

struct TrialStats {
    p50_ms: f64,
    p99_ms: f64,
    min_ms: f64,
    max_ms: f64,
}

fn summarize_samples(samples_us: &mut [u64]) -> TrialStats {
    samples_us.sort_unstable();
    let n = samples_us.len();
    let p50 = samples_us[n / 2] as f64 / 1_000.0;
    let p99_idx = ((n * 99).div_ceil(100)).saturating_sub(1).min(n - 1);
    let p99 = samples_us[p99_idx] as f64 / 1_000.0;
    let min_ms = samples_us[0] as f64 / 1_000.0;
    let max_ms = samples_us[n - 1] as f64 / 1_000.0;
    TrialStats {
        p50_ms: p50,
        p99_ms: p99,
        min_ms,
        max_ms,
    }
}

async fn run_trial(mode: BenchMode, trial_idx: usize) -> TrialStats {
    let host = format!("bench-{trial_idx}.apps.rvisor.test");
    let service_id = format!("tunnel-bench-{trial_idx}");
    let job_id = JobId::new(1, 100 + trial_idx as u64);

    let backend = StubBackend::spawn().await.expect("spawn backend");
    let api = MockBenchApi::spawn(mode, &host, &service_id, job_id, backend.addr)
        .await
        .expect("spawn mock api");

    let api_cfg = ApiClientConfig::new(api.addr).with_bearer_token(SCOPED_ROUTER_TOKEN);
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(60), Duration::from_secs(60)),
    ));
    let pool = Arc::new(ServicePool::new(
        service_id.clone(),
        TENANT_ID,
        BalancingPolicy::RoundRobin,
        false,
    ));
    dir.adopt_service_pool(Arc::clone(&pool))
        .expect("adopt pool");

    let mut push_receiver = if mode == BenchMode::PushActivate {
        let r = MemberPushReceiver::start(
            MemberPushReceiverConfig::new("127.0.0.1:0".parse().unwrap())
                .with_bearer_token(PUSH_BEARER_TOKEN),
            Arc::clone(&dir),
        )
        .expect("start MemberPushReceiver");
        api.set_push_addr(r.local_addr());
        Some(r)
    } else {
        None
    };

    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let wakeup_dyn: Arc<dyn ReplicaWakeup> = Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>;
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            ..ScaleFromZeroConfig::default()
        },
        Arc::clone(&wakeup_dyn),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let mut router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: service_id.clone(),
            tenant_id: TENANT_ID,
            worker_threads: 2,
            auth: ServiceAuthConfig::Public,
            service_hosts: Some(Arc::clone(&dir) as Arc<dyn IngressDirectory>),
            scale_from_zero: Some((Arc::clone(&coord), wakeup_dyn)),
            ..ServiceRouterConfig::default()
        },
        Arc::clone(&pool),
    )
    .expect("start ServiceRouter");

    let router_addr = router.local_addr();
    let cycles = mode.cycles_per_trial();
    let mut samples_us = Vec::with_capacity(cycles);

    // Prime initial directory lookup once so auto_resume target is registered in cache.
    let _ = dir.resolve_hostname(&host).expect("prime lookup");

    for cycle in 0..cycles {
        // Reset sandbox back to paused (zero ready replicas).
        pool.remove_replica(job_id);
        if mode == BenchMode::Polling1000ms {
            api.set_running(false);
            dir.invalidate_hostname(&host);
            let _ = dir.resolve_hostname(&host).expect("re-prime paused lookup");
        }
        wait_router_idle(&router, &coord).await;

        let t0 = Instant::now();
        let status = send_request(router_addr, &host, &format!("/wake-{cycle}")).await;
        let elapsed_us = t0.elapsed().as_micros() as u64;
        assert_eq!(status, StatusCode::OK, "cycle {cycle} failed");
        samples_us.push(elapsed_us);
        wait_router_idle(&router, &coord).await;
    }

    assert_eq!(
        api.resume_calls(),
        cycles,
        "every cycle must trigger one /resume call"
    );
    assert_eq!(
        api.auth_verified_calls(),
        cycles,
        "every /resume call must carry scoped rvrt_* token and service_id"
    );

    if let Some(mut r) = push_receiver.take() {
        r.shutdown();
    }
    wakeup.watcher().stop();
    let _ = router
        .drain_and_shutdown_async(Duration::from_secs(1))
        .await;

    summarize_samples(&mut samples_us)
}

fn median_f64(mut vals: Vec<f64>) -> (f64, f64, f64) {
    vals.sort_by(|a, b| a.total_cmp(b));
    let med = vals[vals.len() / 2];
    (med, vals[0], vals[vals.len() - 1])
}

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("build benchmark tokio runtime");

    println!("=== rvisor-infra-edge auto_resume wake latency benchmark (#2891 D3b) ===");
    println!(
        "trials={TRIALS} fast_cycles={FAST_CYCLES_PER_TRIAL} poll_cycles={POLL_CYCLES_PER_TRIAL} tunnel_watcher_lag={}ms",
        TUNNEL_WATCHER_LAG.as_millis()
    );
    println!();

    let mut medians = Vec::new();
    for mode in [
        BenchMode::PushActivate,
        BenchMode::InlineResume,
        BenchMode::Polling1000ms,
    ] {
        let mut trial_p50s = Vec::with_capacity(TRIALS);
        let mut trial_p99s = Vec::with_capacity(TRIALS);
        println!("mode: {}", mode.label());
        for trial in 0..TRIALS {
            let stats = rt.block_on(run_trial(mode, trial));
            println!(
                "  trial {}: p50={:.3} ms  p99={:.3} ms  min={:.3} ms  max={:.3} ms  (n={})",
                trial + 1,
                stats.p50_ms,
                stats.p99_ms,
                stats.min_ms,
                stats.max_ms,
                mode.cycles_per_trial()
            );
            trial_p50s.push(stats.p50_ms);
            trial_p99s.push(stats.p99_ms);
        }
        let (med_p50, min_p50, max_p50) = median_f64(trial_p50s);
        let (med_p99, min_p99, max_p99) = median_f64(trial_p99s);
        println!(
            "  => median p50={med_p50:.3} ms (spread {min_p50:.3}..{max_p50:.3} ms) | median p99={med_p99:.3} ms (spread {min_p99:.3}..{max_p99:.3} ms)"
        );
        println!();
        medians.push((mode, med_p50));
    }

    let push_p50 = medians[0].1;
    let inline_p50 = medians[1].1;
    let poll_p50 = medians[2].1;
    println!("=== Summary ===");
    println!(
        "pushed_activate vs polling_1000ms: {:.1}x faster ({:.3} ms vs {:.3} ms)",
        poll_p50 / push_p50.max(0.001),
        push_p50,
        poll_p50
    );
    println!(
        "inline_resume   vs polling_1000ms: {:.1}x faster ({:.3} ms vs {:.3} ms)",
        poll_p50 / inline_p50.max(0.001),
        inline_p50,
        poll_p50
    );
}
