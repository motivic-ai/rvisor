use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use http::{Request, Response, StatusCode, Version, header};
use hyper::body::Incoming;
use hyper::client::conn::{http1 as h1_client, http2 as h2_client};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rvisor_protocol::JobId;
use tokio::io::AsyncWriteExt;

use crate::proxy_tier::{
    InFlightLease, IngressResolveError, RequestContext, ScaleFromZeroError, ServicePool,
};
use crate::sni_proxy::ProxyV2Header;

use super::async_util::{DrainCancelToken, Either, QueueWaitTracker, race_biased};
use super::auth::{HashedServiceAuth, SERVICE_TOKEN_PREFIX, ServiceAuthConfig};
use super::config::ServiceRouterConfig;
use super::http_helpers::{
    bearer_credential, build_401_response, build_error_response, build_request_context,
    build_upstream_request, check_request_domain, estimate_request_head_bytes,
    is_websocket_upgrade, strip_h1_hop_by_hop_response_headers,
};
use super::tracking::{ActiveItemGuard, ActiveRegistry, RouterBody, TrackedStreamBody};
use super::upstream_pool::{ReplicaKey, UpstreamPool, connect_tcp_with_timeout};
use super::variant::{VariantResolveError, VariantRouterState};

pub(super) struct RouterCounters {
    pub(super) active_connections: AtomicU64,
    pub(super) held_requests: AtomicU64,
    pub(super) held_total: AtomicU64,
    pub(super) held_served: AtomicU64,
    pub(super) held_timed_out: AtomicU64,
    pub(super) held_rejected: AtomicU64,
    pub(super) held_wake_failed: AtomicU64,
    pub(super) held_abandoned: AtomicU64,
    pub(super) total_requests: AtomicU64,
    pub(super) rejected_auth: AtomicU64,
    pub(super) rejected_503: AtomicU64,
    pub(super) queue_wait: QueueWaitTracker,
}

impl RouterCounters {
    pub(super) fn new() -> Self {
        Self {
            active_connections: AtomicU64::new(0),
            held_requests: AtomicU64::new(0),
            held_total: AtomicU64::new(0),
            held_served: AtomicU64::new(0),
            held_timed_out: AtomicU64::new(0),
            held_rejected: AtomicU64::new(0),
            held_wake_failed: AtomicU64::new(0),
            held_abandoned: AtomicU64::new(0),
            total_requests: AtomicU64::new(0),
            rejected_auth: AtomicU64::new(0),
            rejected_503: AtomicU64::new(0),
            queue_wait: QueueWaitTracker::new(),
        }
    }
}

pub(super) struct RouterCore {
    pub(super) config: ServiceRouterConfig,
    pub(super) pool: Arc<ServicePool>,
    pub(super) variants: VariantRouterState,
    pub(super) last_variant_gen: AtomicU64,
    pub(super) variant_sync_lock: Mutex<bool>,
    pub(super) upstream: Arc<UpstreamPool>,
    pub(super) active: Arc<ActiveRegistry>,
    pub(super) counters: RouterCounters,
}

impl RouterCore {
    pub(super) fn sync_variant_source(&self) {
        let Some(ref source) = self.config.variant_source else {
            return;
        };
        let cur_gen = source.variant_routing_gen();
        if cur_gen == self.last_variant_gen.load(Ordering::Acquire) {
            return;
        }
        let mut synced_from_source = self.variant_sync_lock.lock().unwrap();
        let cur_gen = source.variant_routing_gen();
        if cur_gen == self.last_variant_gen.load(Ordering::Acquire) {
            return;
        }
        match source.variant_routing_for_service(&self.config.service_id) {
            Some(cfg) => {
                if self
                    .variants
                    .apply_config(&cfg, self.config.tenant_id)
                    .is_ok()
                {
                    *synced_from_source = true;
                }
            }
            None => {
                if *synced_from_source || self.config.variant_routing.is_none() {
                    self.variants.disable();
                    *synced_from_source = false;
                }
            }
        }
        self.last_variant_gen.store(cur_gen, Ordering::Release);
    }

    pub(super) fn all_unique_pools(&self) -> Vec<Arc<ServicePool>> {
        let mut pools = vec![Arc::clone(&self.pool)];
        for vp in self.variants.all_pools() {
            if !pools.iter().any(|p| Arc::ptr_eq(p, &vp)) {
                pools.push(vp);
            }
        }
        pools
    }
}

#[derive(Clone)]
pub(super) struct ConnMeta {
    pub(super) client_addr: SocketAddr,
    pub(super) original_dst: SocketAddr,
    pub(super) authority: Option<String>,
    pub(super) proto: &'static str,
}

pub(super) struct ActiveConnGuard {
    pub(super) core: Arc<RouterCore>,
}

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.core
            .counters
            .active_connections
            .fetch_sub(1, Ordering::AcqRel);
    }
}

struct HeldRequestGuard<'a> {
    counter: &'a AtomicU64,
    variant_counter: Option<&'a AtomicU64>,
    outcome: &'a AtomicU64,
}

impl Drop for HeldRequestGuard<'_> {
    fn drop(&mut self) {
        self.outcome.fetch_add(1, Ordering::AcqRel);
        self.counter.fetch_sub(1, Ordering::AcqRel);
        if let Some(vc) = self.variant_counter {
            vc.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

type WsAuthWatch = (Arc<HashedServiceAuth>, Option<(String, [u8; 32])>);

impl RouterCore {
    pub(super) async fn handle_request(
        self: Arc<Self>,
        mut req: Request<Incoming>,
        meta: ConnMeta,
    ) -> Response<RouterBody> {
        self.counters.total_requests.fetch_add(1, Ordering::Relaxed);

        // 0. Host check FIRST: `404` on unknown, unverified or revoked hosts, `503` when no
        //    lookup can answer now, BEFORE auth, pool lookup, or wakeup.
        if let Some(ref hosts) = self.config.service_hosts {
            match check_request_domain(hosts.as_ref(), &self.config, &req, &meta) {
                Ok(resolved) => {
                    if !Arc::ptr_eq(&resolved.pool, &self.pool) {
                        let sfz = resolved.pool.scale_from_zero();
                        if self.pool.scale_from_zero() != sfz {
                            self.pool.set_scale_from_zero(sfz);
                        }
                        self.pool.set_hold_settings(
                            resolved.pool.hold_timeout(),
                            resolved.pool.max_held(),
                        );
                    }
                }
                Err(err) => {
                    let reason = match err {
                        IngressResolveError::Unavailable => {
                            return build_error_response(
                                StatusCode::SERVICE_UNAVAILABLE,
                                Some(1),
                                "host lookup unavailable",
                            );
                        }
                        IngressResolveError::CustomDomainRevoked => "custom domain revoked",
                        IngressResolveError::CustomDomainUnverified => "custom domain not verified",
                        IngressResolveError::NotFound
                        | IngressResolveError::ReservedPlatformDomain => "unknown service host",
                    };
                    return build_error_response(StatusCode::NOT_FOUND, None, reason);
                }
            }
        }

        // 1. Authentication gate — BEFORE touching the pool or triggering scale-from-zero!
        let ws_upgrade = is_websocket_upgrade(&req);
        let ws_auth_watch = if ws_upgrade {
            match &self.config.auth {
                ServiceAuthConfig::HashedTokens(auth) => {
                    let Some(witness) =
                        auth.authenticate(bearer_credential(req.headers()), Instant::now())
                    else {
                        self.counters.rejected_auth.fetch_add(1, Ordering::Relaxed);
                        return build_401_response();
                    };
                    Some((Arc::clone(auth), witness))
                }
                other => {
                    if !other.allows(req.headers()) {
                        self.counters.rejected_auth.fetch_add(1, Ordering::Relaxed);
                        return build_401_response();
                    }
                    None
                }
            }
        } else {
            if !self.config.auth.allows(req.headers()) {
                self.counters.rejected_auth.fetch_add(1, Ordering::Relaxed);
                return build_401_response();
            }
            None
        };
        // An API service token can open other services of the tenant: never hand it to a replica.
        if bearer_credential(req.headers()).is_some_and(|c| c.starts_with(SERVICE_TOKEN_PREFIX)) {
            req.headers_mut().remove(header::AUTHORIZATION);
        }

        // 2. Sync live variant routing config (lock-free fast path when generation is unchanged)
        //    and select target variant — AFTER auth, BEFORE pool acquisition or wakeup!
        self.sync_variant_source();
        let (target_pool, variant_counters) = if self.variants.is_enabled() {
            match self.variants.resolve(req.headers(), req.uri(), &self.pool) {
                Ok(resolved) => {
                    if let Some(uri) = resolved.rewritten_uri {
                        *req.uri_mut() = uri;
                    }
                    if let Some(ref vc) = resolved.counters {
                        vc.total_requests.fetch_add(1, Ordering::Relaxed);
                    }
                    (resolved.pool, resolved.counters)
                }
                Err(VariantResolveError::AmbiguousHeader) => {
                    return build_error_response(
                        StatusCode::BAD_REQUEST,
                        None,
                        "ambiguous variant header",
                    );
                }
                Err(VariantResolveError::InvalidRewrittenUri) => {
                    return build_error_response(
                        StatusCode::BAD_REQUEST,
                        None,
                        "invalid request path",
                    );
                }
                Err(VariantResolveError::UnknownVariant) => {
                    return build_error_response(StatusCode::NOT_FOUND, None, "unknown variant");
                }
            }
        } else {
            (Arc::clone(&self.pool), None)
        };

        // 3. Build RequestContext lazily (zero header allocations unless BoundedConsistentHash needs them).
        let ctx = build_request_context(&target_pool, meta.client_addr, req.headers());

        // 4. Acquire an eligible replica via the target ServicePool (with optional scale-from-zero hold).
        let acquire_start = Instant::now();
        let variant_held = variant_counters.as_deref().map(|vc| &vc.held_requests);
        let lease = match self
            .acquire_replica_or_hold(&target_pool, variant_held, &req, &ctx)
            .await
        {
            Ok(l) => l,
            Err((status, retry_after, reason)) => {
                if status == StatusCode::SERVICE_UNAVAILABLE {
                    self.counters.rejected_503.fetch_add(1, Ordering::Relaxed);
                }
                return build_error_response(status, retry_after, reason);
            }
        };
        self.counters
            .queue_wait
            .record_us(acquire_start.elapsed().as_micros() as u64);

        // 5. Register active stream/request BEFORE connecting upstream so replica/router drain sees it immediately.
        let replica_id = lease.replica_id();
        let replica_addr = lease.addr();
        let (item_guard, cancel) = self.active.register(replica_id);

        // 5. Route WebSocket upgrades vs streaming HTTP/2 & HTTP/1.1 requests.
        if ws_upgrade {
            return self
                .forward_websocket(req, meta, lease, item_guard, cancel, ws_auth_watch)
                .await;
        }

        self.forward_http(
            req,
            meta,
            replica_id,
            replica_addr,
            lease,
            item_guard,
            cancel,
        )
        .await
    }

    async fn acquire_replica_or_hold(
        &self,
        pool: &ServicePool,
        variant_held: Option<&AtomicU64>,
        req: &Request<Incoming>,
        ctx: &RequestContext,
    ) -> Result<InFlightLease, (StatusCode, Option<u64>, &'static str)> {
        if self.variants.is_enabled() {
            let pools = self.all_unique_pools();
            self.upstream.sync_with_pools(&pools);
        } else {
            self.upstream.sync_with_pool(pool);
        }
        let load_ttl = Some(self.config.load_ttl);
        if let Some(lease) = pool.acquire_replica_with_load_ttl(ctx, load_ttl) {
            return Ok(lease);
        }

        let Some((ref coord, ref wakeup)) = self.config.scale_from_zero else {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Some(1),
                "no ready replicas",
            ));
        };

        if !pool.scale_from_zero() {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Some(1),
                "no ready replicas",
            ));
        }

        self.counters.held_requests.fetch_add(1, Ordering::AcqRel);
        if let Some(vh) = variant_held {
            vh.fetch_add(1, Ordering::AcqRel);
        }
        self.counters.held_total.fetch_add(1, Ordering::Relaxed);
        let mut held = HeldRequestGuard {
            counter: &self.counters.held_requests,
            variant_counter: variant_held,
            outcome: &self.counters.held_abandoned,
        };
        let head_bytes = estimate_request_head_bytes(req);

        match coord
            .acquire_or_hold_async(pool, head_bytes, ctx, load_ttl, Some(wakeup))
            .await
        {
            Ok(lease) => {
                held.outcome = &self.counters.held_served;
                Ok(lease)
            }
            Err(ScaleFromZeroError::ColdStartTimeout) => {
                held.outcome = &self.counters.held_timed_out;
                Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some(1),
                    "scale-from-zero cold start timed out",
                ))
            }
            Err(ScaleFromZeroError::HoldLimitExceeded) => {
                held.outcome = &self.counters.held_rejected;
                Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some(2),
                    "scale-from-zero hold limit exceeded",
                ))
            }
            Err(ScaleFromZeroError::NoReadyReplicas) => {
                held.outcome = &self.counters.held_rejected;
                Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some(1),
                    "no ready replicas",
                ))
            }
            Err(ScaleFromZeroError::WakeupFailed(_)) => {
                held.outcome = &self.counters.held_wake_failed;
                Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some(2),
                    "scale-from-zero replica wakeup failed",
                ))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn forward_http(
        &self,
        req: Request<Incoming>,
        meta: ConnMeta,
        replica_id: JobId,
        replica_addr: SocketAddr,
        lease: InFlightLease,
        item_guard: ActiveItemGuard,
        cancel: Arc<DrainCancelToken>,
    ) -> Response<RouterBody> {
        let client_version = req.version();
        let key = ReplicaKey {
            replica_id,
            addr: replica_addr,
            reset_gen: lease.reset_gen(),
        };

        let want_h2 = if self.config.upstream_h2_prior_knowledge {
            true
        } else {
            client_version == Version::HTTP_2 && !self.upstream.is_h2_unsupported(key)
        };

        // When upstream PROXY v2 is enabled, each upstream TCP leg carries the specific
        // client's original IP:port, so we use a dedicated upstream connection rather than a
        // cross-client shared pool.
        if self.config.client_ip_forwarding.emit_proxy_v2 {
            return self
                .forward_http_with_proxy_v2(
                    req,
                    meta,
                    key,
                    want_h2,
                    client_version,
                    lease,
                    item_guard,
                    cancel,
                )
                .await;
        }

        if want_h2 {
            match self.upstream.get_h2_sender(key).await {
                Ok(mut sender) => {
                    if sender.ready().await.is_err() {
                        self.upstream.clear_h2_sender(key);
                        match self.upstream.get_h2_sender(key).await {
                            Ok(s) => sender = s,
                            Err(_) => {
                                return build_error_response(
                                    StatusCode::BAD_GATEWAY,
                                    None,
                                    "upstream h2 reconnect failed",
                                );
                            }
                        }
                        if sender.ready().await.is_err() {
                            return build_error_response(
                                StatusCode::BAD_GATEWAY,
                                None,
                                "upstream h2 not ready",
                            );
                        }
                    }

                    let out_req = build_upstream_request(
                        req,
                        &meta,
                        &self.config.client_ip_forwarding,
                        true,
                        false,
                        replica_addr,
                    );
                    let resp = send_and_wrap_streaming(
                        sender.send_request(out_req),
                        client_version,
                        lease,
                        item_guard,
                        cancel,
                        None,
                    )
                    .await;
                    if resp.status() == StatusCode::BAD_GATEWAY {
                        self.upstream.clear_h2_sender(key);
                    }
                    return resp;
                }
                Err(_) if !self.config.upstream_h2_prior_knowledge => {
                    // Backend may speak HTTP/1.1 only — remember hint and fall back cleanly!
                    self.upstream.mark_h2_unsupported(key);
                }
                Err(_) => {
                    return build_error_response(
                        StatusCode::BAD_GATEWAY,
                        None,
                        "upstream h2 connect failed",
                    );
                }
            }
        }

        // HTTP/1.1 pooled keep-alive path (supports plain HTTP/1.1 and streaming SSE!).
        let mut sender = match self.upstream.checkout_h1_sender(key).await {
            Ok(s) => s,
            Err(_) => {
                return build_error_response(
                    StatusCode::BAD_GATEWAY,
                    None,
                    "upstream http/1.1 connect failed",
                );
            }
        };
        if sender.ready().await.is_err() {
            return build_error_response(
                StatusCode::BAD_GATEWAY,
                None,
                "upstream http/1.1 not ready",
            );
        }

        let out_req = build_upstream_request(
            req,
            &meta,
            &self.config.client_ip_forwarding,
            false,
            false,
            replica_addr,
        );
        let fut = sender.send_request(out_req);
        send_and_wrap_streaming(
            fut,
            client_version,
            lease,
            item_guard,
            cancel,
            Some((key, sender, Arc::clone(&self.upstream))),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn forward_http_with_proxy_v2(
        &self,
        req: Request<Incoming>,
        meta: ConnMeta,
        key: ReplicaKey,
        use_h2: bool,
        client_version: Version,
        lease: InFlightLease,
        item_guard: ActiveItemGuard,
        cancel: Arc<DrainCancelToken>,
    ) -> Response<RouterBody> {
        let mut stream =
            match connect_tcp_with_timeout(key.addr, self.config.upstream_connect_timeout).await {
                Ok(s) => s,
                Err(_) => {
                    return build_error_response(
                        StatusCode::BAD_GATEWAY,
                        None,
                        "upstream connect failed",
                    );
                }
            };

        if let Ok(mut hdr) = ProxyV2Header::proxy(meta.client_addr, meta.original_dst) {
            if let Some(ref auth) = meta.authority {
                hdr = hdr.with_authority(auth);
            }
            if !matches!(
                tokio::time::timeout(
                    self.config.upstream_connect_timeout,
                    stream.write_all(&hdr.encode()),
                )
                .await,
                Ok(Ok(()))
            ) {
                return build_error_response(
                    StatusCode::BAD_GATEWAY,
                    None,
                    "upstream proxy v2 write failed",
                );
            }
        }

        if use_h2 {
            let mut builder = h2_client::Builder::new(TokioExecutor::new());
            builder
                .initial_connection_window_size(4 * 1024 * 1024)
                .initial_stream_window_size(1024 * 1024);
            let Ok(Ok((mut sender, conn))) = tokio::time::timeout(
                self.config.upstream_connect_timeout,
                builder.handshake(TokioIo::new(stream)),
            )
            .await
            else {
                return build_error_response(
                    StatusCode::BAD_GATEWAY,
                    None,
                    "upstream h2 handshake failed",
                );
            };
            tokio::spawn(async move {
                let _ = conn.await;
            });
            if sender.ready().await.is_err() {
                return build_error_response(
                    StatusCode::BAD_GATEWAY,
                    None,
                    "upstream h2 not ready",
                );
            }
            let out_req = build_upstream_request(
                req,
                &meta,
                &self.config.client_ip_forwarding,
                true,
                false,
                key.addr,
            );
            send_and_wrap_streaming(
                sender.send_request(out_req),
                client_version,
                lease,
                item_guard,
                cancel,
                None,
            )
            .await
        } else {
            let Ok(Ok((mut sender, conn))) = tokio::time::timeout(
                self.config.upstream_connect_timeout,
                h1_client::handshake(TokioIo::new(stream)),
            )
            .await
            else {
                return build_error_response(
                    StatusCode::BAD_GATEWAY,
                    None,
                    "upstream http/1.1 handshake failed",
                );
            };
            tokio::spawn(async move {
                let _ = conn.await;
            });
            if sender.ready().await.is_err() {
                return build_error_response(
                    StatusCode::BAD_GATEWAY,
                    None,
                    "upstream http/1.1 not ready",
                );
            }
            let out_req = build_upstream_request(
                req,
                &meta,
                &self.config.client_ip_forwarding,
                false,
                false,
                key.addr,
            );
            send_and_wrap_streaming(
                sender.send_request(out_req),
                client_version,
                lease,
                item_guard,
                cancel,
                None,
            )
            .await
        }
    }

    async fn forward_websocket(
        &self,
        mut req: Request<Incoming>,
        meta: ConnMeta,
        lease: InFlightLease,
        item_guard: ActiveItemGuard,
        cancel: Arc<DrainCancelToken>,
        ws_auth_watch: Option<WsAuthWatch>,
    ) -> Response<RouterBody> {
        let replica_addr = lease.addr();
        let mut stream = match connect_tcp_with_timeout(
            replica_addr,
            self.config.upstream_connect_timeout,
        )
        .await
        {
            Ok(s) => s,
            Err(_) => {
                return build_error_response(
                    StatusCode::BAD_GATEWAY,
                    None,
                    "upstream websocket connect failed",
                );
            }
        };

        if self.config.client_ip_forwarding.emit_proxy_v2
            && let Ok(mut hdr) = ProxyV2Header::proxy(meta.client_addr, meta.original_dst)
        {
            if let Some(ref auth) = meta.authority {
                hdr = hdr.with_authority(auth);
            }
            if !matches!(
                tokio::time::timeout(
                    self.config.upstream_connect_timeout,
                    stream.write_all(&hdr.encode()),
                )
                .await,
                Ok(Ok(()))
            ) {
                return build_error_response(
                    StatusCode::BAD_GATEWAY,
                    None,
                    "upstream websocket proxy v2 write failed",
                );
            }
        }

        let Ok(Ok((mut sender, conn))) = tokio::time::timeout(
            self.config.upstream_connect_timeout,
            h1_client::handshake(TokioIo::new(stream)),
        )
        .await
        else {
            return build_error_response(
                StatusCode::BAD_GATEWAY,
                None,
                "upstream websocket handshake failed",
            );
        };
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });

        let client_upgrade = hyper::upgrade::on(&mut req);
        let out_req = build_upstream_request(
            req,
            &meta,
            &self.config.client_ip_forwarding,
            false,
            true,
            replica_addr,
        );

        let send_outcome = race_biased(cancel.cancelled(), sender.send_request(out_req)).await;
        let Either::Right(Ok(mut upstream_resp)) = send_outcome else {
            return build_error_response(
                StatusCode::BAD_GATEWAY,
                None,
                "upstream websocket upgrade failed",
            );
        };

        if upstream_resp.status() == StatusCode::SWITCHING_PROTOCOLS {
            let upstream_upgrade = hyper::upgrade::on(&mut upstream_resp);
            let mut client_resp = Response::new(RouterBody::empty());
            *client_resp.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
            *client_resp.headers_mut() = upstream_resp.headers().clone();

            // Hold `lease` + `item_guard` for the ENTIRE WebSocket tunnel lifetime!
            tokio::spawn(async move {
                let _lease = lease;
                let _guard = item_guard;
                let stop = async {
                    match ws_auth_watch {
                        Some((auth, witness)) => {
                            let _ =
                                race_biased(cancel.cancelled(), auth.wait_until_revoked(witness))
                                    .await;
                        }
                        None => cancel.cancelled().await,
                    }
                };
                let mut stop = std::pin::pin!(stop);
                let upgraded = race_biased(stop.as_mut(), async move {
                    let c = client_upgrade.await.ok()?;
                    let u = upstream_upgrade.await.ok()?;
                    Some((c, u))
                })
                .await;
                let Either::Right(Some((c_up, u_up))) = upgraded else {
                    return;
                };
                let mut c_io = TokioIo::new(c_up);
                let mut u_io = TokioIo::new(u_up);
                let _ =
                    race_biased(stop, tokio::io::copy_bidirectional(&mut c_io, &mut u_io)).await;
                let _ = c_io.shutdown().await;
                let _ = u_io.shutdown().await;
            });

            client_resp
        } else {
            // Upstream declined the upgrade (e.g. 400/403); stream its response body cleanly.
            let (parts, body) = upstream_resp.into_parts();
            let tracked = TrackedStreamBody {
                inner: body,
                _lease: lease,
                _item_guard: item_guard,
                cancel,
                h1_return: None,
            };
            let mut resp = Response::new(RouterBody::Stream(Box::new(tracked)));
            *resp.status_mut() = parts.status;
            *resp.headers_mut() = parts.headers;
            resp
        }
    }
}

async fn send_and_wrap_streaming<F>(
    send_fut: F,
    client_version: Version,
    lease: InFlightLease,
    item_guard: ActiveItemGuard,
    cancel: Arc<DrainCancelToken>,
    h1_return: Option<(
        ReplicaKey,
        h1_client::SendRequest<Incoming>,
        Arc<UpstreamPool>,
    )>,
) -> Response<RouterBody>
where
    F: Future<Output = Result<Response<Incoming>, hyper::Error>>,
{
    match race_biased(cancel.cancelled(), send_fut).await {
        Either::Left(()) => build_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            Some(1),
            "request cancelled by drain timeout",
        ),
        Either::Right(Ok(upstream_resp)) => {
            let (mut parts, body) = upstream_resp.into_parts();
            if client_version == Version::HTTP_2 {
                strip_h1_hop_by_hop_response_headers(&mut parts.headers);
            }
            let tracked = TrackedStreamBody {
                inner: body,
                _lease: lease,
                _item_guard: item_guard,
                cancel,
                h1_return,
            };
            let mut resp = Response::new(RouterBody::Stream(Box::new(tracked)));
            *resp.status_mut() = parts.status;
            *resp.headers_mut() = parts.headers;
            resp
        }
        Either::Right(Err(_)) => {
            build_error_response(StatusCode::BAD_GATEWAY, None, "upstream request failed")
        }
    }
}
