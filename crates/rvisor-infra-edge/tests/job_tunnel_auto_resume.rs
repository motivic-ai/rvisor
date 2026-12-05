#![forbid(unsafe_code)]

//! End-to-end integration tests for Issue #2891: transparent edge-side HTTP/WebSocket
//! `auto_resume` wake-up for paused job tunnels.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1 as h1_client;
use hyper::server::conn::http1 as h1_server;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use rvisor_common::hex::encode_lower;
use rvisor_infra_edge::api_client::{
    ApiClientConfig, ApiIngressDirectory, ApiIngressDirectoryConfig, ApiReplicaWakeup,
    INGRESS_ACTIVATE_PATH, MemberPushReceiver, MemberPushReceiverConfig, SERVICE_TOKEN_HASH_SCHEME,
    ServiceAuthFeed, ServiceAuthFeedConfig, sandbox_resume_path,
};
use rvisor_infra_edge::proxy_tier::{
    BalancingPolicy, IngressDirectory, ReplicaWakeup, ScaleFromZeroConfig,
    ScaleFromZeroCoordinator, ServicePool,
};
use rvisor_infra_edge::service_router::{
    ServiceAutoscalerSignals, ServiceRouter, ServiceRouterConfig, service_token_hash,
};
use rvisor_protocol::JobId;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const TEST_EPOCH_HEX: &str = "0123456789abcdef";
const TENANT_ID: u64 = 42;
const WAIT_DEADLINE: Duration = Duration::from_secs(10);
const LOOKUP_TTL: Duration = Duration::from_millis(120);
const VALID_TOKEN: &str = "rvst_tok1.supersecretvalue123456";
const WRONG_TOKEN: &str = "rvst_tok1.wrongsecretvalue123456";

fn run_async<F: Future<Output = ()>>(fut: F) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("build test tokio runtime");
    rt.block_on(fut);
}

async fn wait_until(mut pred: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + WAIT_DEADLINE;
    while !pred() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_router_idle(
    router: &ServiceRouter,
    coord: &ScaleFromZeroCoordinator,
) -> ServiceAutoscalerSignals {
    let deadline = Instant::now() + WAIT_DEADLINE;
    loop {
        let sig = router.signals();
        if sig.held_requests == 0
            && sig.in_flight_requests == 0
            && coord.hold_stats().global_held_conns == 0
        {
            return sig;
        }
        assert!(
            Instant::now() < deadline,
            "router did not become idle in time: {sig:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn assert_hold_invariant(sig: &ServiceAutoscalerSignals) {
    assert_eq!(
        sig.held_total,
        sig.held_served
            + sig.held_timed_out
            + sig.held_rejected
            + sig.held_wake_failed
            + sig.held_abandoned,
        "hold counter invariant violated: {sig:?}"
    );
}

/// Minimal HTTP/1.1 + WebSocket echo backend representing the resumed sandbox.
struct StubBackend {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    saw_authorization: Arc<AtomicUsize>,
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
        let hits = Arc::new(AtomicUsize::new(0));
        let saw_authorization = Arc::new(AtomicUsize::new(0));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let hits_bg = Arc::clone(&hits);
        let auth_bg = Arc::clone(&saw_authorization);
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
                let hits_conn = Arc::clone(&hits_bg);
                let auth_conn = Arc::clone(&auth_bg);
                tokio::spawn(async move {
                    let svc = service_fn(move |mut req: Request<Incoming>| {
                        let hits_req = Arc::clone(&hits_conn);
                        let auth_req = Arc::clone(&auth_conn);
                        async move {
                            hits_req.fetch_add(1, Ordering::AcqRel);
                            if req.headers().contains_key(header::AUTHORIZATION) {
                                auth_req.fetch_add(1, Ordering::AcqRel);
                            }
                            let is_ws = req
                                .headers()
                                .get(header::UPGRADE)
                                .and_then(|v| v.to_str().ok())
                                .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
                            if is_ws {
                                let upgrade = hyper::upgrade::on(&mut req);
                                tokio::spawn(async move {
                                    if let Ok(upgraded) = upgrade.await {
                                        let mut io = TokioIo::new(upgraded);
                                        let mut buf = [0u8; 256];
                                        while let Ok(n) = io.read(&mut buf).await {
                                            if n == 0 {
                                                break;
                                            }
                                            if io.write_all(&buf[..n]).await.is_err() {
                                                break;
                                            }
                                        }
                                    }
                                });
                                let resp = Response::builder()
                                    .status(StatusCode::SWITCHING_PROTOCOLS)
                                    .header(header::CONNECTION, "Upgrade")
                                    .header(header::UPGRADE, "websocket")
                                    .body(Full::new(Bytes::new()))
                                    .unwrap();
                                return Ok::<_, Infallible>(resp);
                            }
                            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(
                                b"resumed-ok",
                            ))))
                        }
                    });
                    let _ = h1_server::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .with_upgrades()
                        .await;
                });
            }
        });

        Ok(Self {
            addr,
            hits,
            saw_authorization,
            shutdown_tx,
        })
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum ResumeMode {
    Accept202,
    Accept202InlineReady,
    AlreadyLive409,
    NotResumable409,
}

struct MockApiState {
    host: String,
    service_id: String,
    tenant_id: u64,
    job_id: JobId,
    backend_addr: SocketAddr,
    hold_timeout_ms: u64,
    token_id: String,
    token_salt_hex: String,
    token_hash_hex: String,
    running: AtomicBool,
    resume_mode: Mutex<ResumeMode>,
    version_tx: watch::Sender<u64>,
    resume_calls: Mutex<Vec<(String, String, Option<String>)>>,
    lookup_calls: AtomicUsize,
    version_calls: AtomicUsize,
    version_responses: AtomicUsize,
    wakeup_calls: AtomicUsize,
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

struct MockAutoResumeApi {
    addr: SocketAddr,
    state: Arc<MockApiState>,
    shutdown_tx: watch::Sender<bool>,
}

impl Drop for MockAutoResumeApi {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl MockAutoResumeApi {
    async fn spawn(
        host: &str,
        service_id: &str,
        job_id: JobId,
        backend_addr: SocketAddr,
        hold_timeout_ms: u64,
        token: &str,
        resume_mode: ResumeMode,
    ) -> io::Result<Self> {
        let salt = [0x5au8; 16];
        let hash = service_token_hash(&salt, token.as_bytes());
        let (version_tx, _) = watch::channel(1u64);
        let state = Arc::new(MockApiState {
            host: host.to_owned(),
            service_id: service_id.to_owned(),
            tenant_id: TENANT_ID,
            job_id,
            backend_addr,
            hold_timeout_ms,
            token_id: "tok1".to_owned(),
            token_salt_hex: encode_lower(&salt),
            token_hash_hex: encode_lower(&hash),
            running: AtomicBool::new(false),
            resume_mode: Mutex::new(resume_mode),
            version_tx,
            resume_calls: Mutex::new(Vec::new()),
            lookup_calls: AtomicUsize::new(0),
            version_calls: AtomicUsize::new(0),
            version_responses: AtomicUsize::new(0),
            wakeup_calls: AtomicUsize::new(0),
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
                            let auth_header = req
                                .headers()
                                .get(header::AUTHORIZATION)
                                .and_then(|v| v.to_str().ok())
                                .map(ToOwned::to_owned);
                            let path_and_query = req
                                .uri()
                                .path_and_query()
                                .map_or_else(|| path.clone(), ToString::to_string);
                            let body_bytes = req
                                .into_body()
                                .collect()
                                .await
                                .map(|c| c.to_bytes())
                                .unwrap_or_default();

                            if method == "GET" && path == "/internal/v1/ingress/lookup" {
                                st.lookup_calls.fetch_add(1, Ordering::AcqRel);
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
                                    r#"{{"routable":true,"hostname":"{}","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":{ver},"tenant_id":{},"domain_kind":"platform_wildcard","exposure_mode":"shared_proxy","ownership_state":"platform_wildcard","target":{{"kind":"replica_pool","service_id":"{}","balancing_policy":"round_robin","scale_from_zero":false,"hold_timeout_ms":{},"owner_job_id":"{}","auto_resume":true,"replicas":{replicas}}}}}"#,
                                    st.host,
                                    st.tenant_id,
                                    st.service_id,
                                    st.hold_timeout_ms,
                                    st.job_id
                                );
                                return Ok::<_, Infallible>(json_response(StatusCode::OK, json));
                            }

                            if method == "GET" && path == "/internal/v1/ingress/service-auth" {
                                let json = format!(
                                    r#"{{"service_id":"{}","tenant_id":{},"token_hash":"{SERVICE_TOKEN_HASH_SCHEME}","auth_required":true,"max_age_ms":30000,"tokens":[{{"token_id":"{}","salt_hex":"{}","hash_hex":"{}"}}]}}"#,
                                    st.service_id,
                                    st.tenant_id,
                                    st.token_id,
                                    st.token_salt_hex,
                                    st.token_hash_hex
                                );
                                return Ok::<_, Infallible>(json_response(StatusCode::OK, json));
                            }

                            if method == "GET" && path == "/internal/v1/ingress/version" {
                                st.version_calls.fetch_add(1, Ordering::AcqRel);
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
                                st.version_responses.fetch_add(1, Ordering::AcqRel);
                                let json = format!(
                                    r#"{{"directory_epoch":"{TEST_EPOCH_HEX}","directory_version":{ver}}}"#
                                );
                                return Ok::<_, Infallible>(json_response(StatusCode::OK, json));
                            }

                            if method == "POST"
                                && path == format!("/internal/v1/sandboxes/{}/resume", st.job_id)
                            {
                                let body_str = String::from_utf8_lossy(&body_bytes).into_owned();
                                st.resume_calls.lock().unwrap().push((
                                    path_and_query,
                                    body_str,
                                    auth_header,
                                ));
                                let ver = st.current_version();
                                let mode = *st.resume_mode.lock().unwrap();
                                let (status, json) = match mode {
                                    ResumeMode::Accept202 => (
                                        StatusCode::ACCEPTED,
                                        format!(
                                            r#"{{"state":"starting","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":{ver}}}"#
                                        ),
                                    ),
                                    ResumeMode::Accept202InlineReady => {
                                        let next_ver = ver + 1;
                                        (
                                            StatusCode::ACCEPTED,
                                            format!(
                                                r#"{{"state":"running","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":{next_ver},"ready_member":{{"service_id":"{}","job_id":"{}","endpoint":"{}","tenant_id":{}}}}}"#,
                                                st.service_id,
                                                st.job_id,
                                                st.backend_addr,
                                                st.tenant_id
                                            ),
                                        )
                                    }
                                    ResumeMode::AlreadyLive409 => (
                                        StatusCode::CONFLICT,
                                        format!(
                                            r#"{{"error":"conflict","message":"sandbox is already live","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":{ver}}}"#
                                        ),
                                    ),
                                    ResumeMode::NotResumable409 => (
                                        StatusCode::CONFLICT,
                                        format!(
                                            r#"{{"error":"not_resumable","message":"sandbox exited terminally","directory_epoch":"{TEST_EPOCH_HEX}","directory_version":{ver}}}"#
                                        ),
                                    ),
                                };
                                return Ok::<_, Infallible>(json_response(status, json));
                            }

                            if method == "POST" && path == "/internal/v1/ingress/wakeup" {
                                st.wakeup_calls.fetch_add(1, Ordering::AcqRel);
                                let ver = st.current_version();
                                let json = format!(
                                    r#"{{"directory_epoch":"{TEST_EPOCH_HEX}","directory_version":{ver}}}"#
                                );
                                return Ok::<_, Infallible>(json_response(
                                    StatusCode::ACCEPTED,
                                    json,
                                ));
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

    fn resume_calls(&self) -> Vec<(String, String, Option<String>)> {
        self.state.resume_calls.lock().unwrap().clone()
    }

    fn resume_count(&self) -> usize {
        self.state.resume_calls.lock().unwrap().len()
    }

    fn lookup_calls(&self) -> usize {
        self.state.lookup_calls.load(Ordering::Acquire)
    }

    fn version_calls(&self) -> usize {
        self.state.version_calls.load(Ordering::Acquire)
    }

    fn version_responses(&self) -> usize {
        self.state.version_responses.load(Ordering::Acquire)
    }

    fn wakeup_calls(&self) -> usize {
        self.state.wakeup_calls.load(Ordering::Acquire)
    }

    fn set_running(&self, running: bool) -> u64 {
        self.state.set_running(running)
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

struct AutoResumeHarness {
    api: MockAutoResumeApi,
    backend: StubBackend,
    dir: Arc<ApiIngressDirectory>,
    wakeup: Arc<ApiReplicaWakeup>,
    coord: Arc<ScaleFromZeroCoordinator>,
    _auth_feed: ServiceAuthFeed,
    router: ServiceRouter,
    host: String,
    service_id: String,
    job_id: JobId,
}

impl AutoResumeHarness {
    async fn start(
        label: &str,
        job_seq: u64,
        hold_timeout_ms: u64,
        resume_mode: ResumeMode,
    ) -> Self {
        Self::start_with_router_token(label, job_seq, hold_timeout_ms, resume_mode, None).await
    }

    async fn start_with_router_token(
        label: &str,
        job_seq: u64,
        hold_timeout_ms: u64,
        resume_mode: ResumeMode,
        router_token: Option<&str>,
    ) -> Self {
        let host = format!("{label}.apps.rvisor.test");
        let service_id = format!("tunnel-{label}");
        let job_id = JobId::new(1, job_seq);

        let backend = StubBackend::spawn().await.expect("spawn stub backend");
        let api = MockAutoResumeApi::spawn(
            &host,
            &service_id,
            job_id,
            backend.addr,
            hold_timeout_ms,
            VALID_TOKEN,
            resume_mode,
        )
        .await
        .expect("spawn mock api");

        let mut api_cfg = ApiClientConfig::new(api.addr);
        if let Some(tok) = router_token {
            api_cfg = api_cfg.with_bearer_token(tok);
        }
        let dir = Arc::new(ApiIngressDirectory::new(
            ApiIngressDirectoryConfig::new(api_cfg.clone()).with_ttls(LOOKUP_TTL, LOOKUP_TTL),
        ));
        let pool = Arc::new(ServicePool::new(
            service_id.clone(),
            TENANT_ID,
            BalancingPolicy::RoundRobin,
            false,
        ));
        dir.adopt_service_pool(Arc::clone(&pool))
            .expect("adopt pool");

        let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg.clone(), Arc::clone(&dir)));
        let wakeup_dyn: Arc<dyn ReplicaWakeup> = Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>;
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup_dyn),
        ));
        wakeup.attach_coordinator(Arc::clone(&coord));

        let auth_feed = ServiceAuthFeed::start(ServiceAuthFeedConfig {
            poll_interval: Duration::from_millis(50),
            ..ServiceAuthFeedConfig::new(api_cfg, &service_id, TENANT_ID)
        })
        .expect("start ServiceAuthFeed");

        wait_until(
            || {
                auth_feed
                    .auth()
                    .allows(Some(VALID_TOKEN.as_bytes()), Instant::now())
            },
            "ServiceAuthFeed to load valid token",
        )
        .await;

        let router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: service_id.clone(),
                tenant_id: TENANT_ID,
                worker_threads: 2,
                auth: auth_feed.auth_config(),
                service_hosts: Some(Arc::clone(&dir) as Arc<dyn IngressDirectory>),
                scale_from_zero: Some((Arc::clone(&coord), wakeup_dyn)),
                ..ServiceRouterConfig::default()
            },
            pool,
        )
        .expect("start ServiceRouter");

        Self {
            api,
            backend,
            dir,
            wakeup,
            coord,
            _auth_feed: auth_feed,
            router,
            host,
            service_id,
            job_id,
        }
    }

    async fn shutdown(mut self) {
        self.wakeup.watcher().stop();
        let _ = self
            .router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    }
}

async fn send_h1(
    addr: SocketAddr,
    host: &str,
    path: &str,
    bearer: Option<&str>,
) -> (StatusCode, Option<String>, Bytes) {
    let stream = TcpStream::connect(addr).await.expect("connect router");
    let _ = stream.set_nodelay(true);
    let (mut sender, conn) = h1_client::handshake(TokioIo::new(stream))
        .await
        .expect("h1 handshake");
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });
    sender.ready().await.expect("sender ready");
    let mut builder = Request::builder().uri(path).header(header::HOST, host);
    if let Some(tok) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    let req = builder.body(Full::new(Bytes::new())).unwrap();
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let retry_after = resp
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let body = resp
        .into_body()
        .collect()
        .await
        .expect("read body")
        .to_bytes();
    drop(sender);
    conn_task.abort();
    (status, retry_after, body)
}

#[test]
fn unauthenticated_requests_fail_closed_before_triggering_resume() {
    run_async(async {
        let h = AutoResumeHarness::start("auth-gate", 10, 5_000, ResumeMode::Accept202).await;
        let addr = h.router.local_addr();

        // Missing token -> 401, zero resume calls.
        let (st_none, _, _) = send_h1(addr, &h.host, "/probe", None).await;
        assert_eq!(st_none, StatusCode::UNAUTHORIZED);

        // Wrong token -> 401, zero resume calls.
        let (st_wrong, _, _) = send_h1(addr, &h.host, "/probe", Some(WRONG_TOKEN)).await;
        assert_eq!(st_wrong, StatusCode::UNAUTHORIZED);

        assert_eq!(
            h.api.resume_count(),
            0,
            "unauthenticated requests must never trigger sandbox resume"
        );
        assert_eq!(h.api.wakeup_calls(), 0);
        assert_eq!(h.backend.hits.load(Ordering::Acquire), 0);
        let sig = h.router.signals();
        assert_eq!(sig.rejected_auth, 2);
        assert_eq!(sig.held_total, 0);

        h.shutdown().await;
    });
}

#[test]
fn burst_of_16_requests_coalesces_to_single_resume_and_strips_auth() {
    run_async(async {
        let h = AutoResumeHarness::start("burst16", 11, 10_000, ResumeMode::Accept202).await;
        let addr = h.router.local_addr();
        let host = h.host.clone();

        let mut tasks = Vec::with_capacity(16);
        for i in 0..16 {
            let host_i = host.clone();
            tasks.push(tokio::spawn(async move {
                send_h1(addr, &host_i, &format!("/req-{i}"), Some(VALID_TOKEN)).await
            }));
        }

        wait_until(
            || h.coord.hold_stats().global_held_conns == 16 && h.api.resume_count() == 1,
            "all 16 requests held and 1 resume POST sent",
        )
        .await;

        // Give any concurrent DemandUpdate tasks a brief window to settle and verify no duplicate POSTs.
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            h.api.resume_count(),
            1,
            "concurrent burst must coalesce to a single sandbox resume POST"
        );
        assert_eq!(
            h.api.wakeup_calls(),
            0,
            "auto_resume tunnel must not call replica-pool /v1/internal/ingress/wakeup"
        );

        let calls = h.api.resume_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, sandbox_resume_path(h.job_id));
        assert_eq!(
            calls[0].1,
            format!(r#"{{"service_id":"{}","wait":false}}"#, h.service_id)
        );

        // Transition sandbox to running and bump directory version.
        h.api.set_running(true);

        for t in tasks {
            let (status, _, body) = t.await.unwrap();
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body.as_ref(), b"resumed-ok");
        }

        assert_eq!(h.api.resume_count(), 1);
        assert_eq!(h.backend.hits.load(Ordering::Acquire), 16);
        assert_eq!(
            h.backend.saw_authorization.load(Ordering::Acquire),
            0,
            "rvst_ Authorization header must be stripped before forwarding to sandbox"
        );

        let sig = wait_router_idle(&h.router, &h.coord).await;
        assert_hold_invariant(&sig);
        assert_eq!(sig.held_total, 16);
        assert_eq!(sig.held_served, 16);
        assert_eq!(sig.held_timed_out, 0);
        assert_eq!(sig.held_wake_failed, 0);

        h.shutdown().await;
    });
}

#[test]
fn idempotent_409_already_live_race_still_serves_held_request() {
    run_async(async {
        let h = AutoResumeHarness::start("race409", 12, 10_000, ResumeMode::AlreadyLive409).await;
        let addr = h.router.local_addr();
        let host = h.host.clone();

        let req_task =
            tokio::spawn(async move { send_h1(addr, &host, "/race", Some(VALID_TOKEN)).await });

        wait_until(
            || h.coord.hold_stats().global_held_conns == 1 && h.api.resume_count() == 1,
            "held request and 409 already-live resume call",
        )
        .await;

        // Sandbox finishes becoming routable and directory version advances.
        h.api.set_running(true);

        let (status, _, body) = req_task.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_ref(), b"resumed-ok");

        let sig = wait_router_idle(&h.router, &h.coord).await;
        assert_hold_invariant(&sig);
        assert_eq!(sig.held_total, 1);
        assert_eq!(sig.held_served, 1);
        assert_eq!(sig.held_wake_failed, 0);

        h.shutdown().await;
    });
}

#[test]
fn non_resumable_409_fails_fast_with_503_and_counts_held_wake_failed() {
    run_async(async {
        let h =
            AutoResumeHarness::start("nonresumable", 13, 10_000, ResumeMode::NotResumable409).await;
        let addr = h.router.local_addr();

        let t0 = Instant::now();
        let (status, retry_after, _) = send_h1(addr, &h.host, "/dead", Some(VALID_TOKEN)).await;
        let elapsed = t0.elapsed();

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(retry_after.is_some());
        assert!(
            elapsed < Duration::from_secs(2),
            "expected fast-fail well below 10s hold_timeout_ms, elapsed={elapsed:?}"
        );
        assert_eq!(h.api.resume_count(), 1);

        let sig = wait_router_idle(&h.router, &h.coord).await;
        assert_hold_invariant(&sig);
        assert_eq!(sig.held_total, 1);
        assert_eq!(sig.held_wake_failed, 1);
        assert_eq!(sig.held_timed_out, 0);
        assert_eq!(sig.held_served, 0);

        h.shutdown().await;
    });
}

#[test]
fn cold_start_timeout_returns_503_with_retry_after_and_counts_held_timed_out() {
    run_async(async {
        let h = AutoResumeHarness::start("timeout", 14, 250, ResumeMode::Accept202).await;
        let addr = h.router.local_addr();

        let t0 = Instant::now();
        let (status, retry_after, _) = send_h1(addr, &h.host, "/slow", Some(VALID_TOKEN)).await;
        let elapsed = t0.elapsed();

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            retry_after.is_some(),
            "cold-start timeout 503 must include Retry-After header"
        );
        assert!(
            elapsed >= Duration::from_millis(200) && elapsed < Duration::from_secs(3),
            "expected timeout near 250ms hold_timeout_ms, elapsed={elapsed:?}"
        );
        assert_eq!(h.api.resume_count(), 1);

        let sig = wait_router_idle(&h.router, &h.coord).await;
        assert_hold_invariant(&sig);
        assert_eq!(sig.held_total, 1);
        assert_eq!(sig.held_timed_out, 1);
        assert_eq!(sig.held_served, 0);
        assert_eq!(sig.held_wake_failed, 0);

        h.shutdown().await;
    });
}

#[test]
fn second_pause_and_wake_cycle_triggers_fresh_resume_and_serves_websocket() {
    run_async(async {
        let h = AutoResumeHarness::start("cycle2", 15, 10_000, ResumeMode::Accept202).await;
        let addr = h.router.local_addr();
        let host = h.host.clone();

        // Episode 1: paused -> resume -> 200 OK.
        let host_ep1 = host.clone();
        let ep1 =
            tokio::spawn(async move { send_h1(addr, &host_ep1, "/ep1", Some(VALID_TOKEN)).await });
        wait_until(
            || h.coord.hold_stats().global_held_conns == 1 && h.api.resume_count() == 1,
            "episode 1 hold and resume",
        )
        .await;
        h.api.set_running(true);
        let (st1, _, body1) = ep1.await.unwrap();
        assert_eq!(st1, StatusCode::OK);
        assert_eq!(body1.as_ref(), b"resumed-ok");
        let _ = wait_router_idle(&h.router, &h.coord).await;

        // Pause sandbox again and wait for lookup cache TTL to expire so the pool reconciles to [].
        h.api.set_running(false);
        tokio::time::sleep(LOOKUP_TTL + Duration::from_millis(60)).await;

        // Episode 2: authenticated WebSocket upgrade triggers fresh resume and echoes payload.
        let host_ep2 = host.clone();
        let ep2 = tokio::spawn(async move {
            let stream = TcpStream::connect(addr).await.expect("connect router ws");
            let _ = stream.set_nodelay(true);
            let (mut sender, conn) = h1_client::handshake(TokioIo::new(stream))
                .await
                .expect("ws h1 handshake");
            let conn_task = tokio::spawn(async move {
                let _ = conn.with_upgrades().await;
            });
            sender.ready().await.expect("ws sender ready");
            let req = Request::builder()
                .uri("/ws")
                .header(header::HOST, &host_ep2)
                .header(header::AUTHORIZATION, format!("Bearer {VALID_TOKEN}"))
                .header(header::CONNECTION, "Upgrade")
                .header(header::UPGRADE, "websocket")
                .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
                .header("sec-websocket-version", "13")
                .body(Full::new(Bytes::new()))
                .unwrap();
            let mut resp = sender.send_request(req).await.expect("send ws upgrade");
            assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
            let upgraded = hyper::upgrade::on(&mut resp).await.expect("ws upgrade");
            let mut io = TokioIo::new(upgraded);
            io.write_all(b"ping-after-resume").await.expect("ws write");
            let mut buf = [0u8; 17];
            io.read_exact(&mut buf).await.expect("ws read");
            drop(io);
            drop(sender);
            conn_task.abort();
            buf
        });

        wait_until(
            || h.coord.hold_stats().global_held_conns == 1 && h.api.resume_count() == 2,
            "episode 2 hold and fresh resume",
        )
        .await;
        h.api.set_running(true);

        let echoed = ep2.await.unwrap();
        assert_eq!(&echoed, b"ping-after-resume");
        assert_eq!(h.api.resume_count(), 2);
        assert_eq!(h.backend.saw_authorization.load(Ordering::Acquire), 0);

        let sig = wait_router_idle(&h.router, &h.coord).await;
        assert_hold_invariant(&sig);
        assert_eq!(sig.held_total, 2);
        assert_eq!(sig.held_served, 2);

        h.shutdown().await;
    });
}

async fn send_push_h1(addr: SocketAddr, bearer: Option<&str>, body: String) -> (StatusCode, Bytes) {
    let stream = TcpStream::connect(addr)
        .await
        .expect("connect push receiver");
    let _ = stream.set_nodelay(true);
    let (mut sender, conn) = h1_client::handshake(TokioIo::new(stream))
        .await
        .expect("push h1 handshake");
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });
    sender.ready().await.expect("push sender ready");
    let mut builder = Request::builder()
        .method("POST")
        .uri(INGRESS_ACTIVATE_PATH)
        .header(header::HOST, "127.0.0.1")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(tok) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    let req = builder.body(Full::new(Bytes::from(body))).unwrap();
    let resp = sender.send_request(req).await.expect("send push request");
    let status = resp.status();
    let resp_body = resp
        .into_body()
        .collect()
        .await
        .expect("read push body")
        .to_bytes();
    drop(sender);
    conn_task.abort();
    (status, resp_body)
}

#[test]
fn scoped_router_token_and_pushed_activation_wake_held_request_without_version_poll() {
    run_async(async {
        const SCOPED_ROUTER_TOKEN: &str = "rvrt_scoped_edge_token_abc123";
        const PUSH_TOKEN: &str = "rvrt_push_activate_secret_xyz789";

        let h = AutoResumeHarness::start_with_router_token(
            "pushwake",
            21,
            10_000,
            ResumeMode::Accept202,
            Some(SCOPED_ROUTER_TOKEN),
        )
        .await;

        let mut receiver = MemberPushReceiver::start(
            MemberPushReceiverConfig::new("127.0.0.1:0".parse().unwrap())
                .with_bearer_token(PUSH_TOKEN),
            Arc::clone(&h.dir),
        )
        .expect("start MemberPushReceiver");
        let push_addr = receiver.local_addr();

        let router_addr = h.router.local_addr();
        let host = h.host.clone();
        let req_task = tokio::spawn(async move {
            send_h1(router_addr, &host, "/push-wake", Some(VALID_TOKEN)).await
        });

        wait_until(
            || h.coord.hold_stats().global_held_conns == 1 && h.api.resume_count() == 1,
            "held request and scoped resume POST",
        )
        .await;

        // Verify scoped router token + service_id were sent on /resume.
        let calls = h.api.resume_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, sandbox_resume_path(h.job_id));
        assert_eq!(
            calls[0].1,
            format!(r#"{{"service_id":"{}","wait":false}}"#, h.service_id)
        );
        assert_eq!(
            calls[0].2.as_deref(),
            Some("Bearer rvrt_scoped_edge_token_abc123")
        );

        // Unauthorized (401) and mismatched job_id (403) pushes fail closed and do not wake.
        let bad_body = format!(
            r#"{{"service_id":"{}","job_id":"{}","endpoint":"{}","tenant_id":{}}}"#,
            h.service_id, h.job_id, h.backend.addr, TENANT_ID
        );
        let (st_unauth, _) = send_push_h1(push_addr, Some("rvrt_wrong"), bad_body).await;
        assert_eq!(st_unauth, StatusCode::UNAUTHORIZED);

        let wrong_job = JobId::new(1, 9999);
        let wrong_job_body = format!(
            r#"{{"service_id":"{}","job_id":"{}","endpoint":"{}","tenant_id":{}}}"#,
            h.service_id, wrong_job, h.backend.addr, TENANT_ID
        );
        let (st_job, _) = send_push_h1(push_addr, Some(PUSH_TOKEN), wrong_job_body).await;
        assert_eq!(st_job, StatusCode::FORBIDDEN);
        assert_eq!(
            h.coord.hold_stats().global_held_conns,
            1,
            "rejected pushes must not wake held request"
        );
        assert_eq!(h.backend.hits.load(Ordering::Acquire), 0);

        // Authenticated push activates immediately (< 100 ms) with zero completed /version polls.
        let t_push = Instant::now();
        let ok_body = format!(
            r#"{{"service_id":"{}","job_id":"{}","endpoint":"{}","tenant_id":{},"directory_epoch":"{TEST_EPOCH_HEX}","directory_version":2}}"#,
            h.service_id, h.job_id, h.backend.addr, TENANT_ID
        );
        let (st_ok, resp_body) = send_push_h1(push_addr, Some(PUSH_TOKEN), ok_body).await;
        assert_eq!(st_ok, StatusCode::OK);
        assert!(
            std::str::from_utf8(&resp_body)
                .unwrap()
                .contains(r#""activated":true"#)
        );

        let (status, _, body) = req_task.await.unwrap();
        let wake_elapsed = t_push.elapsed();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_ref(), b"resumed-ok");
        assert!(
            wake_elapsed < Duration::from_millis(100),
            "pushed activation should wake held request in < 100ms, got {wake_elapsed:?}"
        );
        assert_eq!(
            h.api.version_responses(),
            0,
            "pushed activation must wake held request without waiting for GET /internal/v1/ingress/version"
        );
        assert!(
            !h.wakeup.watcher().is_watching(&h.service_id),
            "pushed activation must remove service_id from DirectoryVersionWatcher"
        );

        let sig = wait_router_idle(&h.router, &h.coord).await;
        assert_hold_invariant(&sig);
        assert_eq!(sig.held_total, 1);
        assert_eq!(sig.held_served, 1);

        receiver.shutdown();
        h.shutdown().await;
    });
}

#[test]
fn inline_ready_member_on_resume_response_wakes_immediately_with_zero_version_polls() {
    run_async(async {
        const SCOPED_ROUTER_TOKEN: &str = "rvrt_inline_router_token_456";

        let h = AutoResumeHarness::start_with_router_token(
            "inlinewake",
            22,
            10_000,
            ResumeMode::Accept202InlineReady,
            Some(SCOPED_ROUTER_TOKEN),
        )
        .await;
        let router_addr = h.router.local_addr();

        let t0 = Instant::now();
        let (status, _, body) = send_h1(router_addr, &h.host, "/inline", Some(VALID_TOKEN)).await;
        let elapsed = t0.elapsed();

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_ref(), b"resumed-ok");
        assert!(
            elapsed < Duration::from_millis(250),
            "inline ready-member resume should complete rapidly, elapsed={elapsed:?}"
        );
        assert_eq!(h.api.resume_count(), 1);
        assert_eq!(
            h.api.lookup_calls(),
            1,
            "inline ready-member should require only the initial lookup and zero refresh lookups"
        );
        assert_eq!(
            h.api.version_calls(),
            0,
            "inline ready-member must never start a GET /internal/v1/ingress/version poll"
        );
        assert!(!h.wakeup.watcher().is_watching(&h.service_id));

        let sig = wait_router_idle(&h.router, &h.coord).await;
        assert_hold_invariant(&sig);
        assert_eq!(sig.held_total, 1);
        assert_eq!(sig.held_served, 1);

        h.shutdown().await;
    });
}
