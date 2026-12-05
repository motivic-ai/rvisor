use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use http::Request;
use hyper::body::Incoming;
use hyper::server::conn::http2 as h2_server;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto as auto_server;
use hyper_util::server::graceful::GracefulShutdown;
use rvisor_protocol::JobId;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, oneshot};
use tokio_rustls::TlsAcceptor;

use crate::proxy_tier::{ReplicaDrainReport, ServicePool};

use super::async_util::{Either, race_biased};
use super::config::{
    RouterDrainReport, ServiceAutoscalerSignals, ServiceRouterConfig, TlsKeySource,
};
use super::dispatch::{ActiveConnGuard, ConnMeta, RouterCore, RouterCounters};
use super::http_helpers::GatedHosts;
use super::tls::{ServiceCertResolver, build_rustls_server_config, read_proxy_v2_async};
use super::tracking::ActiveRegistry;
use super::upstream_pool::UpstreamPool;
use super::variant::{VariantRouterState, VariantRule, VariantSignals};

/// Default cap on concurrent client TCP connections accepted by [`ServiceRouter`].
pub const DEFAULT_MAX_CONNECTIONS: usize = 4096;

/// Default inbound PROXY v2 + TLS handshake timeout.
const INBOUND_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

struct ShutdownCommand {
    drain_timeout: Duration,
    reply: oneshot::Sender<RouterDrainReport>,
}

/// First-party per-service tenant-boundary L7 router (`HTTP/2`, `gRPC`, `HTTP/1.1`, `SSE`,
/// `WebSocket`, optional TLS 1.3 + remote signing, PROXY v2 decode, bearer auth, scale-from-zero
/// hold, graceful replica & router draining, and live autoscaler signals).
pub struct ServiceRouter {
    listen_addr: SocketAddr,
    core: Arc<RouterCore>,
    cert_resolver: Option<Arc<ServiceCertResolver>>,
    shutdown_tx: Option<oneshot::Sender<ShutdownCommand>>,
    runtime_thread: Option<JoinHandle<()>>,
}

impl ServiceRouter {
    /// Start a production [`ServiceRouter`] on its own dedicated Tokio runtime with
    /// `config.worker_threads` worker threads (clamped `>= 1`).
    pub fn start(mut config: ServiceRouterConfig, pool: Arc<ServicePool>) -> io::Result<Self> {
        if config.host_lookups_per_sec == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "host_lookups_per_sec must be at least 1",
            ));
        }
        if let Some(inner) = config.service_hosts.take() {
            config.service_hosts = Some(Arc::new(GatedHosts::new(
                inner,
                config.host_lookups_per_sec,
                config.service_id.clone(),
                config.tenant_id,
                &config.known_hosts,
            )));
        }
        let (tls_acceptor, cert_resolver) = match &config.tls {
            Some(tls_cfg) => {
                let (server_cfg, resolver) = build_rustls_server_config(
                    tls_cfg,
                    &config.service_id,
                    config.tenant_id,
                    config.service_hosts.clone(),
                )?;
                (Some(TlsAcceptor::from(server_cfg)), Some(resolver))
            }
            None => (None, None),
        };

        let variants = match &config.variant_routing {
            Some(vr_cfg) => VariantRouterState::from_config(vr_cfg, config.tenant_id)
                .map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?,
            None => VariantRouterState::disabled(),
        };

        let worker_threads = config.worker_threads.max(1);
        let listen_bind = config.listen_addr;
        let connect_timeout = config.upstream_connect_timeout;
        let service_name = config.service_id.clone();

        let core = Arc::new(RouterCore {
            config,
            pool,
            variants,
            last_variant_gen: AtomicU64::new(0),
            variant_sync_lock: Mutex::new(false),
            upstream: Arc::new(UpstreamPool::new(connect_timeout)),
            active: Arc::new(ActiveRegistry::new()),
            counters: RouterCounters::new(),
        });
        core.sync_variant_source();

        let (ready_tx, ready_rx) = mpsc::channel::<io::Result<SocketAddr>>();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<ShutdownCommand>();
        let core_bg = Arc::clone(&core);

        let runtime_thread = thread::Builder::new()
            .name(format!("rvisor-svc-router-{service_name}"))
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

                    run_router_loop(listener, local_addr, tls_acceptor, core_bg, shutdown_rx).await;
                });
            })?;

        let listen_addr = ready_rx
            .recv()
            .map_err(|_| io::Error::other("service router exited before bind"))??;

        Ok(Self {
            listen_addr,
            core,
            cert_resolver,
            shutdown_tx: Some(shutdown_tx),
            runtime_thread: Some(runtime_thread),
        })
    }

    /// Return the actual bound socket address of this router.
    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// Access the live [`ServicePool`] backing this router.
    pub fn pool(&self) -> &Arc<ServicePool> {
        &self.core.pool
    }

    /// Hot-register or replace a named variant [`ServicePool`] on this running router.
    ///
    /// Validates `variant` name and requires `pool.tenant_id() == config.tenant_id`.
    pub fn upsert_variant(
        &self,
        variant: impl Into<String>,
        pool: Arc<ServicePool>,
    ) -> io::Result<()> {
        self.core
            .variants
            .upsert_variant(variant.into(), pool, self.core.config.tenant_id)
            .map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))
    }

    /// Remove a named variant pool from this running router.
    pub fn remove_variant(&self, variant: &str) -> bool {
        self.core.variants.remove_variant(variant)
    }

    /// Atomically replace the ordered [`VariantRule`] list and optional `default_variant`.
    pub fn set_variant_rules(
        &self,
        rules: Vec<VariantRule>,
        default_variant: Option<String>,
    ) -> io::Result<()> {
        self.core
            .variants
            .set_rules(rules, default_variant)
            .map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))
    }

    /// Snapshot live observability counters for one named variant.
    pub fn variant_signals(&self, variant: &str) -> Option<VariantSignals> {
        self.core.sync_variant_source();
        self.core.variants.variant_signals(variant)
    }

    /// Snapshot live observability counters for every configured variant, sorted by variant name.
    pub fn all_variant_signals(&self) -> Vec<VariantSignals> {
        self.core.sync_variant_source();
        self.core.variants.all_variant_signals()
    }

    /// Dynamically install or rotate a per-domain TLS certificate ([`TlsKeySource::LocalDer`]
    /// or [`TlsKeySource::RemoteSigner`]) for `hostname` on this running TLS router.
    ///
    /// With [`ServiceRouterConfig::service_hosts`] set, installing a certificate never bypasses
    /// the directory: every handshake still needs `hostname` to resolve to this service as a
    /// verified custom domain.
    pub fn upsert_custom_domain_cert(
        &self,
        hostname: &str,
        key_source: &TlsKeySource,
    ) -> io::Result<()> {
        let Some(ref resolver) = self.cert_resolver else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "cannot install custom domain cert on a non-TLS ServiceRouter",
            ));
        };
        resolver.upsert_custom_cert(hostname, key_source)
    }

    /// Remove a previously installed per-domain TLS certificate for `hostname`.
    pub fn remove_custom_domain_cert(&self, hostname: &str) -> bool {
        let Some(ref resolver) = self.cert_resolver else {
            return false;
        };
        resolver.remove_custom_cert(hostname)
    }

    /// Snapshot live autoscaler & operational signals.
    pub fn signals(&self) -> ServiceAutoscalerSignals {
        self.core.sync_variant_source();
        let (p50, p99) = self.core.counters.queue_wait.percentiles_us();
        let pools = self.core.all_unique_pools();
        let in_flight_requests: u64 = pools.iter().map(|p| p.total_in_flight()).sum();
        let ready_replicas: usize = pools.iter().map(|p| p.eligible_replica_count()).sum();
        let draining_replicas: usize = pools.iter().map(|p| p.draining_replica_count()).sum();
        ServiceAutoscalerSignals {
            service_id: self.core.config.service_id.clone(),
            in_flight_requests,
            held_requests: self.core.counters.held_requests.load(Ordering::Acquire),
            held_total: self.core.counters.held_total.load(Ordering::Acquire),
            held_served: self.core.counters.held_served.load(Ordering::Acquire),
            held_timed_out: self.core.counters.held_timed_out.load(Ordering::Acquire),
            held_rejected: self.core.counters.held_rejected.load(Ordering::Acquire),
            held_wake_failed: self.core.counters.held_wake_failed.load(Ordering::Acquire),
            held_abandoned: self.core.counters.held_abandoned.load(Ordering::Acquire),
            active_connections: self
                .core
                .counters
                .active_connections
                .load(Ordering::Acquire),
            ready_replicas,
            draining_replicas,
            total_requests: self.core.counters.total_requests.load(Ordering::Acquire),
            rejected_auth: self.core.counters.rejected_auth.load(Ordering::Acquire),
            rejected_503: self.core.counters.rejected_503.load(Ordering::Acquire),
            queue_wait_p50_us: p50,
            queue_wait_p99_us: p99,
        }
    }

    /// Evict all pooled upstream connections for `replica_id` and advance its reset
    /// generation across pools attached to this router without removing or draining it.
    pub fn reset_replica_connections(&self, replica_id: JobId) {
        for pool in self.core.all_unique_pools() {
            pool.mark_replica_reset(replica_id);
        }
        self.core.upstream.evict_replica(replica_id);
    }

    /// Gracefully drain one departing replica synchronously:
    /// 1. Marks `replica_id` as `Draining` in `ServicePool` (zero new traffic immediately).
    /// 2. Evicts cached idle upstream connections for `replica_id`.
    /// 3. Allows active H2 streams, SSE streams, and WebSocket tunnels on `replica_id` to
    ///    complete cleanly up to `drain_timeout`.
    /// 4. Cancels/resets only stragglers on `replica_id` at `drain_timeout` (never disturbing
    ///    healthy replicas) and removes `replica_id` from the pool.
    pub fn begin_replica_drain(
        &self,
        replica_id: JobId,
        drain_timeout: Duration,
    ) -> ReplicaDrainReport {
        let start = Instant::now();
        let deadline = start + drain_timeout;

        for pool in self.core.all_unique_pools() {
            pool.mark_replica_draining(replica_id, deadline);
        }
        self.core.upstream.evict_replica(replica_id);

        let initial = {
            let mut items = self.core.active.items.lock().unwrap();
            let init = items
                .values()
                .filter(|i| i.replica_id == replica_id)
                .count();
            while items.values().any(|i| i.replica_id == replica_id) {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let wait_for = deadline.saturating_duration_since(now);
                let (next, _) = self.core.active.cv.wait_timeout(items, wait_for).unwrap();
                items = next;
            }
            init
        };

        let remaining = self.core.active.count_for_replica(replica_id);
        let drained_gracefully = initial.saturating_sub(remaining);

        if remaining > 0 {
            self.core.active.cancel_replica(replica_id);
            let cleanup_deadline = Instant::now() + Duration::from_secs(1);
            let mut items = self.core.active.items.lock().unwrap();
            while items.values().any(|i| i.replica_id == replica_id)
                && Instant::now() < cleanup_deadline
            {
                let wait_for = cleanup_deadline.saturating_duration_since(Instant::now());
                let (next, _) = self.core.active.cv.wait_timeout(items, wait_for).unwrap();
                items = next;
            }
        }

        for pool in self.core.all_unique_pools() {
            pool.remove_replica(replica_id);
        }
        self.core.upstream.evict_replica(replica_id);

        ReplicaDrainReport {
            service_id: self.core.config.service_id.clone(),
            replica_id,
            drained_gracefully,
            forcibly_reset: remaining,
            elapsed: start.elapsed(),
        }
    }

    /// Async variant of [`Self::begin_replica_drain`] safe to await on any Tokio runtime.
    pub async fn begin_replica_drain_async(
        &self,
        replica_id: JobId,
        drain_timeout: Duration,
    ) -> ReplicaDrainReport {
        let start = Instant::now();
        let deadline = start + drain_timeout;

        for pool in self.core.all_unique_pools() {
            pool.mark_replica_draining(replica_id, deadline);
        }
        self.core.upstream.evict_replica(replica_id);

        let initial = self.core.active.count_for_replica(replica_id);
        loop {
            let notified = self.core.active.notify.notified();
            if self.core.active.count_for_replica(replica_id) == 0 {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait_for = deadline.saturating_duration_since(now);
            let _ = tokio::time::timeout(wait_for, notified).await;
        }

        let remaining = self.core.active.count_for_replica(replica_id);
        let drained_gracefully = initial.saturating_sub(remaining);

        if remaining > 0 {
            self.core.active.cancel_replica(replica_id);
            let cleanup_deadline = Instant::now() + Duration::from_secs(1);
            loop {
                let notified = self.core.active.notify.notified();
                if self.core.active.count_for_replica(replica_id) == 0 {
                    break;
                }
                let now = Instant::now();
                if now >= cleanup_deadline {
                    break;
                }
                let wait_for = cleanup_deadline.saturating_duration_since(now);
                let _ = tokio::time::timeout(wait_for, notified).await;
            }
        }

        for pool in self.core.all_unique_pools() {
            pool.remove_replica(replica_id);
        }
        self.core.upstream.evict_replica(replica_id);

        ReplicaDrainReport {
            service_id: self.core.config.service_id.clone(),
            replica_id,
            drained_gracefully,
            forcibly_reset: remaining,
            elapsed: start.elapsed(),
        }
    }

    /// Gracefully drain and stop the entire router (self-upgrade path):
    /// 1. Stops accepting new TCP connections immediately.
    /// 2. Signals HTTP/2 `GOAWAY(NO_ERROR)` and HTTP/1.1 graceful close on every active client
    ///    connection via `hyper_util::server::graceful::GracefulShutdown`.
    /// 3. Waits up to `drain_timeout` for active requests, streams, and WebSockets to finish.
    /// 4. Cancels any remaining stragglers at `drain_timeout` and joins the router runtime.
    pub fn drain_and_shutdown(&mut self, drain_timeout: Duration) -> RouterDrainReport {
        let start = Instant::now();
        let Some(tx) = self.shutdown_tx.take() else {
            return RouterDrainReport {
                service_id: self.core.config.service_id.clone(),
                drained_gracefully: 0,
                forcibly_reset: 0,
                elapsed: start.elapsed(),
            };
        };

        let (reply_tx, reply_rx) = oneshot::channel();
        let _ = tx.send(ShutdownCommand {
            drain_timeout,
            reply: reply_tx,
        });

        let report = reply_rx
            .blocking_recv()
            .unwrap_or_else(|_| RouterDrainReport {
                service_id: self.core.config.service_id.clone(),
                drained_gracefully: 0,
                forcibly_reset: 0,
                elapsed: start.elapsed(),
            });

        if let Some(h) = self.runtime_thread.take() {
            let _ = h.join();
        }
        if let Some(ref reporter) = self.core.config.load_reporter {
            reporter.stop();
        }
        report
    }

    /// Async variant of [`Self::drain_and_shutdown`] safe to await on any Tokio runtime.
    pub async fn drain_and_shutdown_async(&mut self, drain_timeout: Duration) -> RouterDrainReport {
        let start = Instant::now();
        let Some(tx) = self.shutdown_tx.take() else {
            return RouterDrainReport {
                service_id: self.core.config.service_id.clone(),
                drained_gracefully: 0,
                forcibly_reset: 0,
                elapsed: start.elapsed(),
            };
        };

        let (reply_tx, reply_rx) = oneshot::channel();
        let _ = tx.send(ShutdownCommand {
            drain_timeout,
            reply: reply_tx,
        });

        let report = reply_rx.await.unwrap_or_else(|_| RouterDrainReport {
            service_id: self.core.config.service_id.clone(),
            drained_gracefully: 0,
            forcibly_reset: 0,
            elapsed: start.elapsed(),
        });

        if let Some(h) = self.runtime_thread.take() {
            let _ = tokio::task::spawn_blocking(move || h.join()).await;
        }
        if let Some(reporter) = self.core.config.load_reporter.clone() {
            let _ = tokio::task::spawn_blocking(move || reporter.stop()).await;
        }
        report
    }
}

impl Drop for ServiceRouter {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let (reply_tx, _reply_rx) = oneshot::channel();
            let _ = tx.send(ShutdownCommand {
                drain_timeout: Duration::from_millis(200),
                reply: reply_tx,
            });
        }
        if let Some(h) = self.runtime_thread.take() {
            let _ = h.join();
        }
        if let Some(ref reporter) = self.core.config.load_reporter {
            reporter.stop();
        }
    }
}

async fn run_router_loop(
    listener: TcpListener,
    local_addr: SocketAddr,
    tls_acceptor: Option<TlsAcceptor>,
    core: Arc<RouterCore>,
    mut shutdown_rx: oneshot::Receiver<ShutdownCommand>,
) {
    let graceful = GracefulShutdown::new();
    let conn_permits = Arc::new(Semaphore::new(DEFAULT_MAX_CONNECTIONS));

    let shutdown_cmd = loop {
        match race_biased(&mut shutdown_rx, listener.accept()).await {
            Either::Left(res) => break res.ok(),
            Either::Right(Ok((stream, peer_addr))) => {
                let Ok(permit) = Arc::clone(&conn_permits).try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let _ = stream.set_nodelay(true);
                core.counters
                    .active_connections
                    .fetch_add(1, Ordering::AcqRel);
                let conn_guard = ActiveConnGuard {
                    core: Arc::clone(&core),
                };
                let core_c = Arc::clone(&core);
                let tls_c = tls_acceptor.clone();
                let watcher = graceful.watcher();

                tokio::spawn(async move {
                    let _permit = permit;
                    let _conn_guard = conn_guard;
                    serve_client_connection(stream, peer_addr, local_addr, tls_c, core_c, watcher)
                        .await;
                });
            }
            Either::Right(Err(_)) => {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    };

    // Stop accepting new connections immediately.
    drop(listener);

    let drain_start = Instant::now();
    let drain_timeout = shutdown_cmd
        .as_ref()
        .map_or(core.config.drain_timeout, |c| c.drain_timeout);
    let initial_items = core.active.total_count();

    // Signal HTTP/2 GOAWAY(NO_ERROR) & HTTP/1.1 close on every active connection,
    // and also wait for any upgraded WebSockets tracked in `core.active`.
    let drain_all = async {
        graceful.shutdown().await;
        loop {
            let notified = core.active.notify.notified();
            if core.active.total_count() == 0 {
                break;
            }
            notified.await;
        }
    };

    let timed_out = tokio::time::timeout(drain_timeout, drain_all)
        .await
        .is_err();

    let remaining = core.active.total_count();
    let drained_gracefully = initial_items.saturating_sub(remaining);

    if timed_out || remaining > 0 {
        core.active.cancel_all();
        let cleanup_deadline = Instant::now() + Duration::from_millis(500);
        loop {
            let notified = core.active.notify.notified();
            if core.active.total_count() == 0 || Instant::now() >= cleanup_deadline {
                break;
            }
            let wait_for = cleanup_deadline.saturating_duration_since(Instant::now());
            let _ = tokio::time::timeout(wait_for, notified).await;
        }
    }

    core.upstream.evict_all();

    if let Some(cmd) = shutdown_cmd {
        let _ = cmd.reply.send(RouterDrainReport {
            service_id: core.config.service_id.clone(),
            drained_gracefully,
            forcibly_reset: remaining,
            elapsed: drain_start.elapsed(),
        });
    }
}

async fn serve_client_connection(
    mut stream: TcpStream,
    peer_addr: SocketAddr,
    local_addr: SocketAddr,
    tls_acceptor: Option<TlsAcceptor>,
    core: Arc<RouterCore>,
    watcher: hyper_util::server::graceful::Watcher,
) {
    // 1. Optional inbound HAProxy PROXY protocol v2 decode BEFORE TLS handshake.
    let (client_addr, original_dst, authority) = if core.config.expect_proxy_v2 {
        match tokio::time::timeout(INBOUND_HANDSHAKE_TIMEOUT, read_proxy_v2_async(&mut stream))
            .await
        {
            Ok(Ok(hdr)) => (
                hdr.src_addr.unwrap_or(peer_addr),
                hdr.dst_addr.unwrap_or(local_addr),
                hdr.authority().map(str::to_owned),
            ),
            _ => return,
        }
    } else {
        (peer_addr, local_addr, None)
    };

    // 2. Optional TLS termination.
    match tls_acceptor {
        Some(acc) => {
            let Ok(Ok(tls_stream)) =
                tokio::time::timeout(INBOUND_HANDSHAKE_TIMEOUT, acc.accept(stream)).await
            else {
                return;
            };
            let alpn_is_h2 = tls_stream.get_ref().1.alpn_protocol() == Some(b"h2");
            let sni_host = tls_stream
                .get_ref()
                .1
                .server_name()
                .map(str::to_owned)
                .or(authority);
            let meta = ConnMeta {
                client_addr,
                original_dst,
                authority: sni_host,
                proto: "https",
            };
            let svc = service_fn(move |req: Request<Incoming>| {
                let core_r = Arc::clone(&core);
                let meta_r = meta.clone();
                async move { Ok::<_, Infallible>(core_r.handle_request(req, meta_r).await) }
            });

            if alpn_is_h2 {
                // Fast path for TLS+ALPN `h2`: direct hyper HTTP/2 server (no auto-peek overhead).
                let mut h2_builder = h2_server::Builder::new(TokioExecutor::new());
                h2_builder
                    .timer(TokioTimer::new())
                    .max_concurrent_streams(1024)
                    .initial_connection_window_size(4 * 1024 * 1024)
                    .initial_stream_window_size(1024 * 1024)
                    .keep_alive_interval(Some(Duration::from_secs(30)))
                    .keep_alive_timeout(Duration::from_secs(20));
                let conn = h2_builder.serve_connection(TokioIo::new(tls_stream), svc);
                let _ = watcher.watch(conn).await;
            } else {
                let mut auto = auto_server::Builder::new(TokioExecutor::new());
                auto.http1()
                    .timer(TokioTimer::new())
                    .header_read_timeout(Duration::from_secs(10));
                auto.http2()
                    .timer(TokioTimer::new())
                    .max_concurrent_streams(1024)
                    .initial_connection_window_size(4 * 1024 * 1024)
                    .initial_stream_window_size(1024 * 1024)
                    .keep_alive_interval(Some(Duration::from_secs(30)))
                    .keep_alive_timeout(Duration::from_secs(20));
                let conn = auto.serve_connection_with_upgrades(TokioIo::new(tls_stream), svc);
                let _ = watcher.watch(conn).await;
            }
        }
        None => {
            let meta = ConnMeta {
                client_addr,
                original_dst,
                authority,
                proto: "http",
            };
            let svc = service_fn(move |req: Request<Incoming>| {
                let core_r = Arc::clone(&core);
                let meta_r = meta.clone();
                async move { Ok::<_, Infallible>(core_r.handle_request(req, meta_r).await) }
            });
            let mut auto = auto_server::Builder::new(TokioExecutor::new());
            auto.http1()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(10));
            auto.http2()
                .timer(TokioTimer::new())
                .max_concurrent_streams(1024)
                .initial_connection_window_size(4 * 1024 * 1024)
                .initial_stream_window_size(1024 * 1024)
                .keep_alive_interval(Some(Duration::from_secs(30)))
                .keep_alive_timeout(Duration::from_secs(20));
            let conn = auto.serve_connection_with_upgrades(TokioIo::new(stream), svc);
            let _ = watcher.watch(conn).await;
        }
    }
}
