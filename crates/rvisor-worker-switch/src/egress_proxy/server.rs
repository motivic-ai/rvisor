//! Per-worker zero-trust MITM egress secret-injection proxy server.

use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::task::{Context, Poll};
use std::thread::{self, JoinHandle};

use bytes::Bytes;
use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::client::conn::http1 as h1_client;
use hyper::server::conn::http1 as h1_server;
use hyper::service::service_fn;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use rvisor_common::base64;
use rvisor_protocol::{JobId, ProjectId};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio_rustls::TlsAcceptor;

use crate::crypto::ct_eq;

use super::cert::{EphemeralCa, now_unix_secs};
use super::substitute::{substitute_body, substitute_headers};
use super::types::{
    EgressProxyConfig, EgressProxyError, EgressProxyStats, EgressSecretRule, PROXY_AUTH_USERNAME,
    SandboxProxyHandle, generate_proxy_token,
};
use super::upstream::{
    UpstreamResolveError, build_upstream_tls_connector, connect_tcp, connect_tls,
    parse_connect_authority, parse_http_target, resolve_and_admit,
};

/// Maximum number of minted leaf `ServerConfig` entries cached per sandbox.
const MAX_CACHED_LEAF_CERTS: usize = 256;

/// Refresh a cached leaf certificate if it is within 10 minutes of expiry.
const LEAF_REFRESH_MARGIN_SECS: i64 = 600;

enum ProxyBody {
    Incoming(Incoming),
    Full(Full<Bytes>),
}

impl ProxyBody {
    fn empty() -> Self {
        Self::Full(Full::new(Bytes::new()))
    }

    fn from_bytes(bytes: Bytes) -> Self {
        Self::Full(Full::new(bytes))
    }

    fn from_text(text: &'static str) -> Self {
        Self::Full(Full::new(Bytes::from_static(text.as_bytes())))
    }
}

impl Body for ProxyBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.get_mut() {
            Self::Incoming(body) => Pin::new(body).poll_frame(cx),
            Self::Full(body) => match Pin::new(body).poll_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(frame))),
                Poll::Ready(Some(Err(never))) => match never {},
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            },
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Incoming(body) => body.is_end_stream(),
            Self::Full(body) => body.is_end_stream(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Incoming(body) => body.size_hint(),
            Self::Full(body) => body.size_hint(),
        }
    }
}

enum ReadBodyError {
    TooLarge,
    Hyper,
}

async fn read_body_bounded(mut body: Incoming, max_bytes: usize) -> Result<Vec<u8>, ReadBodyError> {
    if body.size_hint().lower() > max_bytes as u64 {
        return Err(ReadBodyError::TooLarge);
    }
    let mut buf = Vec::new();
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res.map_err(|_| ReadBodyError::Hyper)?;
        if let Ok(data) = frame.into_data() {
            if buf.len().saturating_add(data.len()) > max_bytes {
                return Err(ReadBodyError::TooLarge);
            }
            buf.extend_from_slice(&data);
        }
    }
    Ok(buf)
}

struct CachedLeaf {
    server_config: Arc<rustls::ServerConfig>,
    expires_at_unix_secs: i64,
}

struct SandboxEntry {
    job_id: JobId,
    token: String,
    ca: EphemeralCa,
    rules: RwLock<Arc<Vec<EgressSecretRule>>>,
    leaf_cache: Mutex<HashMap<String, CachedLeaf>>,
}

impl fmt::Debug for SandboxEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SandboxEntry")
            .field("job_id", &self.job_id)
            .field("token", &"[REDACTED]")
            .field("ca", &self.ca)
            .finish()
    }
}

impl SandboxEntry {
    fn matching_rules(&self, host: &str) -> Vec<EgressSecretRule> {
        let snap = Arc::clone(&self.rules.read().unwrap());
        snap.iter()
            .filter(|r| r.matches_host(host))
            .cloned()
            .collect()
    }

    fn has_matching_rule(&self, host: &str) -> bool {
        let snap = Arc::clone(&self.rules.read().unwrap());
        snap.iter().any(|r| r.matches_host(host))
    }

    fn get_or_mint_server_config(
        &self,
        host: &str,
    ) -> Result<Arc<rustls::ServerConfig>, EgressProxyError> {
        let now = now_unix_secs();
        {
            let cache = self.leaf_cache.lock().unwrap();
            if let Some(entry) = cache.get(host)
                && entry.expires_at_unix_secs > now + LEAF_REFRESH_MARGIN_SECS
            {
                return Ok(Arc::clone(&entry.server_config));
            }
        }

        let (server_config, expires_at_unix_secs) = self.ca.build_leaf_server_config(host)?;

        let mut cache = self.leaf_cache.lock().unwrap();
        if cache.len() >= MAX_CACHED_LEAF_CERTS && !cache.contains_key(host) {
            cache.retain(|_, v| v.expires_at_unix_secs > now + LEAF_REFRESH_MARGIN_SECS);
            if cache.len() >= MAX_CACHED_LEAF_CERTS
                && let Some(evict_key) = cache.keys().next().cloned()
            {
                cache.remove(&evict_key);
            }
        }
        cache.insert(
            host.to_owned(),
            CachedLeaf {
                server_config: Arc::clone(&server_config),
                expires_at_unix_secs,
            },
        );
        Ok(server_config)
    }
}

#[derive(Default)]
struct ProxyCounters {
    active_connections: AtomicU64,
    auth_failures: AtomicU64,
    ssrf_blocked: AtomicU64,
    connect_passthrough: AtomicU64,
    connect_mitm: AtomicU64,
    http_forwarded: AtomicU64,
    header_substitutions: AtomicU64,
    body_substitutions: AtomicU64,
    body_too_large: AtomicU64,
    upstream_errors: AtomicU64,
}

struct ProxyCore {
    config: EgressProxyConfig,
    upstream_tls: tokio_rustls::TlsConnector,
    sandboxes: RwLock<HashMap<JobId, Arc<SandboxEntry>>>,
    counters: ProxyCounters,
}

impl ProxyCore {
    fn authenticate(&self, headers: &HeaderMap) -> Option<Arc<SandboxEntry>> {
        let (user, token) = parse_basic_proxy_auth(headers)?;
        if !ct_eq(user.as_bytes(), PROXY_AUTH_USERNAME.as_bytes()) {
            return None;
        }
        let map = self.sandboxes.read().unwrap();
        let mut matched: Option<Arc<SandboxEntry>> = None;
        for entry in map.values() {
            if ct_eq(entry.token.as_bytes(), token.as_bytes()) {
                matched = Some(Arc::clone(entry));
            }
        }
        matched
    }

    fn get_sandbox(&self, job_id: JobId) -> Option<Arc<SandboxEntry>> {
        self.sandboxes.read().unwrap().get(&job_id).cloned()
    }
}

struct ActiveConnGuard {
    core: Arc<ProxyCore>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.core
            .counters
            .active_connections
            .fetch_sub(1, Ordering::Relaxed);
    }
}

/// Per-worker zero-trust MITM egress secret-injection proxy server.
pub struct EgressProxyServer {
    listen_addr: SocketAddr,
    core: Arc<ProxyCore>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    runtime_thread: Option<JoinHandle<()>>,
}

impl EgressProxyServer {
    /// Start the egress proxy server on its own dedicated Tokio runtime.
    pub fn start(mut config: EgressProxyConfig) -> Result<Self, EgressProxyError> {
        if config.max_connections == 0 {
            return Err(EgressProxyError::InvalidConfig(
                "max_connections must be at least 1",
            ));
        }
        if config.worker_threads == 0 {
            return Err(EgressProxyError::InvalidConfig(
                "worker_threads must be at least 1",
            ));
        }
        if config.connect_timeout.is_zero() || config.handshake_timeout.is_zero() {
            return Err(EgressProxyError::InvalidConfig(
                "connect_timeout and handshake_timeout must be non-zero",
            ));
        }

        // Normalize host_overrides keys to lowercase for case-insensitive matching.
        let normalized_overrides: HashMap<String, SocketAddr> = config
            .host_overrides
            .drain()
            .map(|(k, v)| (k.to_ascii_lowercase(), v))
            .collect();
        config.host_overrides = normalized_overrides;

        let upstream_tls = build_upstream_tls_connector(&config.extra_upstream_roots_der)?;
        let listen_bind = config.listen_addr;
        let worker_threads = config.worker_threads;

        let core = Arc::new(ProxyCore {
            config,
            upstream_tls,
            sandboxes: RwLock::new(HashMap::new()),
            counters: ProxyCounters::default(),
        });

        let (ready_tx, ready_rx) = mpsc::channel::<io::Result<SocketAddr>>();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let core_bg = Arc::clone(&core);

        let runtime_thread = thread::Builder::new()
            .name("rvisor-egress-proxy".to_owned())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(worker_threads)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };

                rt.block_on(async move {
                    let listener = match TcpListener::bind(listen_bind).await {
                        Ok(l) => l,
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };
                    let local_addr = match listener.local_addr() {
                        Ok(a) => a,
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };
                    let _ = ready_tx.send(Ok(local_addr));

                    run_accept_loop(listener, core_bg, shutdown_rx).await;
                });
            })?;

        let listen_addr = ready_rx
            .recv()
            .map_err(|_| io::Error::other("egress proxy runtime exited before bind"))??;

        Ok(Self {
            listen_addr,
            core,
            shutdown_tx: Some(shutdown_tx),
            runtime_thread: Some(runtime_thread),
        })
    }

    /// Return the actual bound socket address of this proxy server.
    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// Register (or replace) a sandbox with its egress secret rules, generating a fresh
    /// per-sandbox ephemeral ECDSA P-256 Root CA and cryptographically random `proxy_token`.
    ///
    /// If `job_id` is already registered (for example when a newer placement attempt or epoch
    /// supersedes an earlier one in `rvisor-worker`), the previous entry's token and CA are
    /// atomically replaced. Callers that want duplicate registration to fail with
    /// [`EgressProxyError::SandboxAlreadyRegistered`] should use [`Self::register_sandbox_exclusive`].
    pub fn register_sandbox(
        &self,
        job_id: JobId,
        tenant_id: ProjectId,
        rules: Vec<EgressSecretRule>,
    ) -> Result<SandboxProxyHandle, EgressProxyError> {
        self.register_sandbox_inner(job_id, tenant_id, rules, false)
    }

    /// Register a sandbox with its egress secret rules, failing with
    /// [`EgressProxyError::SandboxAlreadyRegistered`] if `job_id` is already registered.
    pub fn register_sandbox_exclusive(
        &self,
        job_id: JobId,
        tenant_id: ProjectId,
        rules: Vec<EgressSecretRule>,
    ) -> Result<SandboxProxyHandle, EgressProxyError> {
        self.register_sandbox_inner(job_id, tenant_id, rules, true)
    }

    fn register_sandbox_inner(
        &self,
        job_id: JobId,
        tenant_id: ProjectId,
        rules: Vec<EgressSecretRule>,
        exclusive: bool,
    ) -> Result<SandboxProxyHandle, EgressProxyError> {
        for rule in &rules {
            rule.validate()?;
        }
        if exclusive && self.core.sandboxes.read().unwrap().contains_key(&job_id) {
            return Err(EgressProxyError::SandboxAlreadyRegistered(job_id));
        }

        let ca = EphemeralCa::generate()?;
        let token = generate_proxy_token()?;
        let placeholder_envs: Vec<(String, String)> = rules
            .iter()
            .filter_map(|r| {
                r.env_name
                    .as_ref()
                    .map(|env| (env.clone(), r.placeholder.clone()))
            })
            .collect();

        let handle = SandboxProxyHandle::new(
            job_id,
            tenant_id,
            ca.ca_cert_pem().to_owned(),
            ca.ca_cert_der().to_vec(),
            token.clone(),
            placeholder_envs,
        );

        let entry = Arc::new(SandboxEntry {
            job_id,
            token,
            ca,
            rules: RwLock::new(Arc::new(rules)),
            leaf_cache: Mutex::new(HashMap::new()),
        });

        let mut map = self.core.sandboxes.write().unwrap();
        if exclusive && map.contains_key(&job_id) {
            return Err(EgressProxyError::SandboxAlreadyRegistered(job_id));
        }
        map.insert(job_id, entry);
        Ok(handle)
    }

    /// Immediately revoke a sandbox's proxy token and drop its ephemeral CA and secrets.
    ///
    /// Returns `true` if a sandbox was registered for `job_id`.
    pub fn unregister_sandbox(&self, job_id: JobId) -> bool {
        self.core
            .sandboxes
            .write()
            .unwrap()
            .remove(&job_id)
            .is_some()
    }

    /// Atomically replace a registered sandbox's secret rules (for live secret rotation)
    /// while preserving its ephemeral CA and proxy token.
    pub fn update_sandbox_rules(
        &self,
        job_id: JobId,
        rules: Vec<EgressSecretRule>,
    ) -> Result<(), EgressProxyError> {
        for rule in &rules {
            rule.validate()?;
        }
        let Some(entry) = self.core.get_sandbox(job_id) else {
            return Err(EgressProxyError::SandboxNotFound(job_id));
        };
        *entry.rules.write().unwrap() = Arc::new(rules);
        Ok(())
    }

    /// Snapshot live operational counters.
    pub fn stats(&self) -> EgressProxyStats {
        let c = &self.core.counters;
        let registered_sandboxes = self.core.sandboxes.read().unwrap().len() as u64;
        EgressProxyStats {
            registered_sandboxes,
            active_connections: c.active_connections.load(Ordering::Relaxed),
            auth_failures: c.auth_failures.load(Ordering::Relaxed),
            ssrf_blocked: c.ssrf_blocked.load(Ordering::Relaxed),
            connect_passthrough: c.connect_passthrough.load(Ordering::Relaxed),
            connect_mitm: c.connect_mitm.load(Ordering::Relaxed),
            http_forwarded: c.http_forwarded.load(Ordering::Relaxed),
            header_substitutions: c.header_substitutions.load(Ordering::Relaxed),
            body_substitutions: c.body_substitutions.load(Ordering::Relaxed),
            body_too_large: c.body_too_large.load(Ordering::Relaxed),
            upstream_errors: c.upstream_errors.load(Ordering::Relaxed),
        }
    }

    /// Stop accepting new connections and shut down the proxy runtime thread.
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.runtime_thread.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for EgressProxyServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

enum Either<A, B> {
    Left(A),
    Right(B),
}

async fn race_biased<A, B, FA, FB>(fut_a: FA, fut_b: FB) -> Either<A, B>
where
    FA: Future<Output = A>,
    FB: Future<Output = B>,
{
    let mut fut_a = std::pin::pin!(fut_a);
    let mut fut_b = std::pin::pin!(fut_b);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(a) = fut_a.as_mut().poll(cx) {
            return Poll::Ready(Either::Left(a));
        }
        if let Poll::Ready(b) = fut_b.as_mut().poll(cx) {
            return Poll::Ready(Either::Right(b));
        }
        Poll::Pending
    })
    .await
}

async fn run_accept_loop(
    listener: TcpListener,
    core: Arc<ProxyCore>,
    mut shutdown_rx: oneshot::Receiver<()>,
) {
    let conn_sem = Arc::new(Semaphore::new(core.config.max_connections));

    loop {
        match race_biased(&mut shutdown_rx, listener.accept()).await {
            Either::Left(_) => break,
            Either::Right(Ok((stream, _peer))) => {
                let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let _ = stream.set_nodelay(true);
                core.counters
                    .active_connections
                    .fetch_add(1, Ordering::Relaxed);
                let guard = Arc::new(ActiveConnGuard {
                    core: Arc::clone(&core),
                    _permit: permit,
                });
                let core_conn = Arc::clone(&core);
                tokio::spawn(async move {
                    serve_proxy_connection(stream, core_conn, guard).await;
                });
            }
            Either::Right(Err(_)) => {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
    }
}

async fn serve_proxy_connection(
    stream: TcpStream,
    core: Arc<ProxyCore>,
    guard: Arc<ActiveConnGuard>,
) {
    let service = service_fn(move |req: Request<Incoming>| {
        let core = Arc::clone(&core);
        let guard = Arc::clone(&guard);
        async move { Ok::<_, Infallible>(handle_proxy_request(req, core, guard).await) }
    });

    let _ = h1_server::Builder::new()
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await;
}

async fn handle_proxy_request(
    req: Request<Incoming>,
    core: Arc<ProxyCore>,
    guard: Arc<ActiveConnGuard>,
) -> Response<ProxyBody> {
    let Some(sandbox) = core.authenticate(req.headers()) else {
        core.counters.auth_failures.fetch_add(1, Ordering::Relaxed);
        return response_proxy_auth_required();
    };

    if req.method() == Method::CONNECT {
        handle_connect_request(req, sandbox, core, guard).await
    } else {
        handle_plain_http_request(req, sandbox, core).await
    }
}

async fn handle_connect_request(
    req: Request<Incoming>,
    sandbox: Arc<SandboxEntry>,
    core: Arc<ProxyCore>,
    guard: Arc<ActiveConnGuard>,
) -> Response<ProxyBody> {
    let raw_target = match req.uri().authority() {
        Some(auth) => auth.as_str().to_owned(),
        None => req.uri().to_string(),
    };
    let (host, port) = match parse_connect_authority(&raw_target) {
        Ok(parsed) => parsed,
        Err(_) => return response_status(StatusCode::BAD_REQUEST, "malformed CONNECT target"),
    };

    let target_addr = match resolve_and_admit(&host, port, &core.config).await {
        Ok(addr) => addr,
        Err(UpstreamResolveError::BlockedIp) => {
            core.counters.ssrf_blocked.fetch_add(1, Ordering::Relaxed);
            return response_status(StatusCode::FORBIDDEN, "upstream destination blocked");
        }
        Err(UpstreamResolveError::DnsFailed) => {
            core.counters
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            return response_status(StatusCode::BAD_GATEWAY, "upstream DNS resolution failed");
        }
    };

    if !sandbox.has_matching_rule(&host) {
        // Blind passthrough: zero TLS termination, zero certificate minting.
        let mut upstream_tcp = match connect_tcp(target_addr, core.config.connect_timeout).await {
            Ok(s) => s,
            Err(_) => {
                core.counters
                    .upstream_errors
                    .fetch_add(1, Ordering::Relaxed);
                return response_status(StatusCode::BAD_GATEWAY, "upstream TCP connect failed");
            }
        };
        core.counters
            .connect_passthrough
            .fetch_add(1, Ordering::Relaxed);

        let upgrade = hyper::upgrade::on(req);
        tokio::spawn(async move {
            let _conn_guard = guard;
            let Ok(upgraded) = upgrade.await else {
                return;
            };
            let mut client_io = TokioIo::new(upgraded);
            let _ = tokio::io::copy_bidirectional(&mut client_io, &mut upstream_tcp).await;
        });

        return Response::builder()
            .status(StatusCode::OK)
            .body(ProxyBody::empty())
            .expect("valid 200 CONNECT response");
    }

    // Selective MITM: allowlisted host matches >= 1 rule for this sandbox.
    let server_cfg = match sandbox.get_or_mint_server_config(&host) {
        Ok(cfg) => cfg,
        Err(_) => {
            core.counters
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            return response_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to mint leaf certificate",
            );
        }
    };

    let upstream_tls = match connect_tls(
        &core.upstream_tls,
        &host,
        target_addr,
        core.config.connect_timeout,
        core.config.handshake_timeout,
    )
    .await
    {
        Ok(s) => s,
        Err(_) => {
            core.counters
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            return response_status(StatusCode::BAD_GATEWAY, "upstream TLS connect failed");
        }
    };

    core.counters.connect_mitm.fetch_add(1, Ordering::Relaxed);
    let upgrade = hyper::upgrade::on(req);
    let job_id = sandbox.job_id;
    let core_mitm = Arc::clone(&core);

    tokio::spawn(async move {
        let _conn_guard = guard;
        run_mitm_tunnel(
            upgrade,
            server_cfg,
            upstream_tls,
            job_id,
            host,
            target_addr,
            core_mitm,
        )
        .await;
    });

    Response::builder()
        .status(StatusCode::OK)
        .body(ProxyBody::empty())
        .expect("valid 200 CONNECT response")
}

async fn run_mitm_tunnel(
    upgrade: OnUpgrade,
    server_cfg: Arc<rustls::ServerConfig>,
    upstream_tls: tokio_rustls::client::TlsStream<TcpStream>,
    job_id: JobId,
    host: String,
    target_addr: SocketAddr,
    core: Arc<ProxyCore>,
) {
    let Ok(upgraded) = upgrade.await else {
        return;
    };

    let acceptor = TlsAcceptor::from(server_cfg);
    let Ok(Ok(guest_tls)) = tokio::time::timeout(
        core.config.handshake_timeout,
        acceptor.accept(TokioIo::new(upgraded)),
    )
    .await
    else {
        return;
    };

    let Ok((sender, conn)) = h1_client::handshake(TokioIo::new(upstream_tls)).await else {
        core.counters
            .upstream_errors
            .fetch_add(1, Ordering::Relaxed);
        return;
    };
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let upstream_sender: Arc<tokio::sync::Mutex<Option<h1_client::SendRequest<ProxyBody>>>> =
        Arc::new(tokio::sync::Mutex::new(Some(sender)));
    let host_arc = Arc::new(host);

    let service = service_fn(move |inner_req: Request<Incoming>| {
        let core = Arc::clone(&core);
        let host_arc = Arc::clone(&host_arc);
        let upstream_sender = Arc::clone(&upstream_sender);
        async move {
            Ok::<_, Infallible>(
                handle_mitm_http_request(
                    inner_req,
                    job_id,
                    &host_arc,
                    target_addr,
                    upstream_sender,
                    core,
                )
                .await,
            )
        }
    });

    let _ = h1_server::Builder::new()
        .serve_connection(TokioIo::new(guest_tls), service)
        .await;
}

async fn handle_mitm_http_request(
    req: Request<Incoming>,
    job_id: JobId,
    host: &str,
    target_addr: SocketAddr,
    upstream_sender: Arc<tokio::sync::Mutex<Option<h1_client::SendRequest<ProxyBody>>>>,
    core: Arc<ProxyCore>,
) -> Response<ProxyBody> {
    let Some(sandbox) = core.get_sandbox(job_id) else {
        core.counters.auth_failures.fetch_add(1, Ordering::Relaxed);
        return response_proxy_auth_required();
    };

    if let Err((status, msg)) = validate_request_host_matches(&req, host, true) {
        return response_status(status, msg);
    }

    let matching_rules = sandbox.matching_rules(host);
    let out_req = match apply_substitution(req, &matching_rules, &core.counters).await {
        Ok(r) => r,
        Err(resp) => return *resp,
    };

    let mut guard = upstream_sender.lock().await;
    let needs_reconnect = match guard.as_mut() {
        Some(s) => s.is_closed() || s.ready().await.is_err(),
        None => true,
    };
    if needs_reconnect {
        *guard = None;
        let Ok(fresh_tls) = connect_tls(
            &core.upstream_tls,
            host,
            target_addr,
            core.config.connect_timeout,
            core.config.handshake_timeout,
        )
        .await
        else {
            core.counters
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            return response_status(StatusCode::BAD_GATEWAY, "upstream TLS reconnect failed");
        };
        let Ok((mut sender, conn)) = h1_client::handshake(TokioIo::new(fresh_tls)).await else {
            core.counters
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            return response_status(StatusCode::BAD_GATEWAY, "upstream HTTP handshake failed");
        };
        tokio::spawn(async move {
            let _ = conn.await;
        });
        if sender.ready().await.is_err() {
            core.counters
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            return response_status(StatusCode::BAD_GATEWAY, "upstream connection not ready");
        }
        *guard = Some(sender);
    }

    let sender = guard.as_mut().expect("upstream sender initialized");
    match sender.send_request(out_req).await {
        Ok(resp) => resp.map(ProxyBody::Incoming),
        Err(_) => {
            *guard = None;
            core.counters
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            response_status(StatusCode::BAD_GATEWAY, "upstream request failed")
        }
    }
}

async fn handle_plain_http_request(
    mut req: Request<Incoming>,
    sandbox: Arc<SandboxEntry>,
    core: Arc<ProxyCore>,
) -> Response<ProxyBody> {
    strip_proxy_headers(req.headers_mut());

    let (host, port, origin_uri) = match parse_http_target(req.uri()) {
        Ok(parsed) => parsed,
        Err(_) => return response_status(StatusCode::BAD_REQUEST, "malformed HTTP proxy URI"),
    };

    if let Err((status, msg)) = validate_request_host_matches(&req, &host, false) {
        return response_status(status, msg);
    }

    let target_addr = match resolve_and_admit(&host, port, &core.config).await {
        Ok(addr) => addr,
        Err(UpstreamResolveError::BlockedIp) => {
            core.counters.ssrf_blocked.fetch_add(1, Ordering::Relaxed);
            return response_status(StatusCode::FORBIDDEN, "upstream destination blocked");
        }
        Err(UpstreamResolveError::DnsFailed) => {
            core.counters
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            return response_status(StatusCode::BAD_GATEWAY, "upstream DNS resolution failed");
        }
    };

    *req.uri_mut() = origin_uri;
    if !req.headers().contains_key(header::HOST) {
        let host_hdr = if port == 80 {
            host.clone()
        } else {
            format!("{host}:{port}")
        };
        if let Ok(val) = HeaderValue::from_str(&host_hdr) {
            req.headers_mut().insert(header::HOST, val);
        }
    }

    let matching_rules = sandbox.matching_rules(&host);
    let out_req = match apply_substitution(req, &matching_rules, &core.counters).await {
        Ok(r) => r,
        Err(resp) => return *resp,
    };

    let tcp = match connect_tcp(target_addr, core.config.connect_timeout).await {
        Ok(s) => s,
        Err(_) => {
            core.counters
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            return response_status(StatusCode::BAD_GATEWAY, "upstream TCP connect failed");
        }
    };

    let (mut sender, conn) = match h1_client::handshake(TokioIo::new(tcp)).await {
        Ok(pair) => pair,
        Err(_) => {
            core.counters
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            return response_status(StatusCode::BAD_GATEWAY, "upstream HTTP handshake failed");
        }
    };
    tokio::spawn(async move {
        let _ = conn.await;
    });

    if sender.ready().await.is_err() {
        core.counters
            .upstream_errors
            .fetch_add(1, Ordering::Relaxed);
        return response_status(StatusCode::BAD_GATEWAY, "upstream connection not ready");
    }

    match sender.send_request(out_req).await {
        Ok(resp) => {
            core.counters.http_forwarded.fetch_add(1, Ordering::Relaxed);
            resp.map(ProxyBody::Incoming)
        }
        Err(_) => {
            core.counters
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            response_status(StatusCode::BAD_GATEWAY, "upstream request failed")
        }
    }
}

async fn apply_substitution(
    req: Request<Incoming>,
    matching_rules: &[EgressSecretRule],
    counters: &ProxyCounters,
) -> Result<Request<ProxyBody>, Box<Response<ProxyBody>>> {
    let (mut parts, body) = req.into_parts();
    strip_proxy_headers(&mut parts.headers);

    if matching_rules.is_empty() {
        return Ok(Request::from_parts(parts, ProxyBody::Incoming(body)));
    }

    match substitute_headers(&mut parts.headers, matching_rules) {
        Ok(count) => {
            if count > 0 {
                counters
                    .header_substitutions
                    .fetch_add(count as u64, Ordering::Relaxed);
            }
        }
        Err(_) => {
            return Err(Box::new(response_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                "secret substitution produced invalid header value",
            )));
        }
    }

    let body_max = matching_rules
        .iter()
        .filter(|r| r.scope.body)
        .map(|r| r.scope.max_body_bytes)
        .max();

    let Some(max_body_bytes) = body_max else {
        // Zero buffering when no matching rule enables body substitution.
        return Ok(Request::from_parts(parts, ProxyBody::Incoming(body)));
    };

    let raw_bytes = match read_body_bounded(body, max_body_bytes).await {
        Ok(b) => b,
        Err(ReadBodyError::TooLarge) => {
            counters.body_too_large.fetch_add(1, Ordering::Relaxed);
            return Err(Box::new(response_status(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body exceeds secret substitution max_body_bytes",
            )));
        }
        Err(ReadBodyError::Hyper) => {
            return Err(Box::new(response_status(
                StatusCode::BAD_REQUEST,
                "failed to read request body",
            )));
        }
    };

    let (replaced, body_count) = substitute_body(&raw_bytes, matching_rules);
    if body_count > 0 {
        counters
            .body_substitutions
            .fetch_add(body_count as u64, Ordering::Relaxed);
    }

    let had_transfer_encoding = parts.headers.remove(header::TRANSFER_ENCODING).is_some();
    let had_content_length = parts.headers.contains_key(header::CONTENT_LENGTH);
    if (!replaced.is_empty() || had_content_length || had_transfer_encoding)
        && let Ok(len_val) = HeaderValue::from_str(&replaced.len().to_string())
    {
        parts.headers.insert(header::CONTENT_LENGTH, len_val);
    }

    Ok(Request::from_parts(
        parts,
        ProxyBody::from_bytes(Bytes::from(replaced)),
    ))
}

fn strip_proxy_headers(headers: &mut HeaderMap) {
    headers.remove(header::PROXY_AUTHORIZATION);
    headers.remove(HeaderName::from_static("proxy-connection"));
}

fn parse_basic_proxy_auth(headers: &HeaderMap) -> Option<(String, String)> {
    let val = headers.get(header::PROXY_AUTHORIZATION)?.to_str().ok()?;
    let trimmed = val.trim();
    let (scheme, rest) = trimmed.split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = base64::decode_std(rest.trim()).ok()?;
    let decoded_str = String::from_utf8(decoded).ok()?;
    let (user, token) = decoded_str.split_once(':')?;
    Some((user.to_owned(), token.to_owned()))
}

fn response_proxy_auth_required() -> Response<ProxyBody> {
    Response::builder()
        .status(StatusCode::PROXY_AUTHENTICATION_REQUIRED)
        .header(
            header::PROXY_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"rvisor-egress\""),
        )
        .body(ProxyBody::from_text("proxy authentication required"))
        .expect("valid 407 response")
}

fn validate_request_host_matches(
    req: &Request<Incoming>,
    expected_host: &str,
    require_host_header: bool,
) -> Result<(), (StatusCode, &'static str)> {
    let expected = expected_host.trim_end_matches('.');

    if let Some(auth) = req.uri().authority() {
        let uri_host = auth
            .host()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.');
        if !uri_host.eq_ignore_ascii_case(expected) {
            return Err((
                StatusCode::FORBIDDEN,
                "request authority does not match target host",
            ));
        }
    }

    let mut host_iter = req.headers().get_all(header::HOST).iter();
    let Some(first_host) = host_iter.next() else {
        if require_host_header {
            return Err((StatusCode::BAD_REQUEST, "missing Host header"));
        }
        return Ok(());
    };
    if host_iter.next().is_some() {
        return Err((StatusCode::BAD_REQUEST, "multiple Host headers"));
    }

    let raw = first_host
        .to_str()
        .map_err(|_| (StatusCode::BAD_REQUEST, "non-UTF-8 Host header"))?;
    let parsed_host =
        extract_host_without_port(raw).ok_or((StatusCode::BAD_REQUEST, "malformed Host header"))?;
    if !parsed_host.eq_ignore_ascii_case(expected) {
        return Err((
            StatusCode::FORBIDDEN,
            "Host header does not match target host",
        ));
    }

    Ok(())
}

fn extract_host_without_port(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed.is_ascii()
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b == b'\r' || b == b'\n' || b == b'/' || b == b'@')
    {
        return None;
    }

    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest.find(']')?;
        let ipv6 = &rest[..end];
        let tail = &rest[end + 1..];
        if !tail.is_empty() {
            let port_str = tail.strip_prefix(':')?;
            let port: u16 = port_str.parse().ok()?;
            if port == 0 {
                return None;
            }
        }
        let _: std::net::Ipv6Addr = ipv6.parse().ok()?;
        return Some(ipv6.to_ascii_lowercase());
    }

    let host = if let Some((h, p)) = trimmed.rsplit_once(':') {
        if h.contains(':') {
            return None;
        }
        let port: u16 = p.parse().ok()?;
        if port == 0 {
            return None;
        }
        h
    } else {
        trimmed
    };

    let normalized = host.trim_end_matches('.');
    if normalized.is_empty() {
        return None;
    }
    Some(normalized.to_ascii_lowercase())
}

fn response_status(status: StatusCode, msg: &'static str) -> Response<ProxyBody> {
    Response::builder()
        .status(status)
        .body(ProxyBody::from_text(msg))
        .expect("valid error response")
}
