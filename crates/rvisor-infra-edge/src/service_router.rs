#![forbid(unsafe_code)]

//! Production Per-Service Tenant-Boundary L7 Router (`ServiceRouter`).
//!
//! Promotes the Issue #101 Candidate (c) tenant-boundary L7 router from evaluation into
//! first-party production code:
//! - Strictly declarative configuration (`ServiceRouterConfig`) — ZERO tenant code executes inside
//!   the router process.
//! - TLS 1.3 (+ TLS 1.2 for local keys) termination via `rustls` (`ring` crypto provider),
//!   supporting both local DER private keys and out-of-process remote signing via
//!   [`AsyncRemoteSignerPool`] (so tenant private keys never reside inside the router process).
//! - Optional inbound HAProxy PROXY protocol v2 decoding (`expect_proxy_v2`) to recover the real
//!   external client IP:port and authority from [`crate::proxy_tier::ProxyTierServer`], paired
//!   with anti-spoofing `X-Forwarded-For` + RFC 7239 `Forwarded` injection and optional upstream
//!   PROXY v2.
//! - Constant-time bearer-token authentication (`ring::constant_time::verify_slices_are_equal`)
//!   evaluated BEFORE touching [`ServicePool`] or triggering scale-from-zero so unauthenticated
//!   probes can never wake replicas from zero.
//! - Full protocol support: multiplexed HTTP/2 (including gRPC headers, trailers, and streaming
//!   bodies), HTTP/1.1 keep-alive, chunked SSE (`text/event-stream`), and bidirectional WebSocket
//!   (`101 Switching Protocols`) upgrades.
//! - All four named [`BalancingPolicy`] strategies via [`ServicePool`], with RAII
//!   [`InFlightLease`] held across the full lifetime of streaming responses and WebSockets.
//! - Per-request/per-stream scale-from-zero hold via [`ScaleFromZeroCoordinator`] +
//!   [`ReplicaWakeup`], returning `503 Service Unavailable` + `Retry-After` on timeout/cap.
//! - Bounded graceful draining for both departing replicas (`begin_replica_drain`) and router
//!   self-upgrades (`drain_and_shutdown` sending HTTP/2 `GOAWAY(NO_ERROR)`).
//! - Live lock-free autoscaler metrics snapshot (`ServiceAutoscalerSignals`).

use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, mpsc};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{self, HeaderName, HeaderValue};
use http::{Request, Response, StatusCode, Uri, Version};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::client::conn::{http1 as h1_client, http2 as h2_client};
use hyper::server::conn::http2 as h2_server;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto as auto_server;
use hyper_util::server::graceful::GracefulShutdown;
use rustls::server::ResolvesServerCert;
use rustls::sign::{CertifiedKey, Signer, SigningKey};
use rustls::{ServerConfig, SignatureAlgorithm, SignatureScheme};
use rustls_pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
};
use rvisor_protocol::{JobId, TenantId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot, watch};
use tokio_rustls::TlsAcceptor;

use crate::api_client::{AsyncRemoteSignerPool, RemoteSignScheme, SignRequest};
use crate::proxy_tier::{
    BalancingPolicy, ClientIpForwardingConfig, HashKeySource, InFlightLease, ReplicaDrainReport,
    ReplicaWakeup, RequestContext, ScaleFromZeroCoordinator, ScaleFromZeroError, ServicePool,
    inject_client_ip_headers,
};
use crate::proxy_tier::{IngressDirectory, IngressResolveError, ResolvedService};
use crate::service_domains::{
    extract_host_without_port, matches_wildcard_service_domain, normalize_dns_hostname,
    normalize_service_domain,
};
use crate::sni_proxy::{PROXY_V2_SIGNATURE, ProxyV2Header};

/// Whether a router started WITHOUT the API requires a bearer token by default (Issue #210).
///
/// Governs [`ServiceAuthConfig::default_for_service`], [`ServiceAuthConfig::for_service`],
/// [`ServiceRouterConfig::with_default_service_auth`] and the standalone `service-router` CLI.
/// An API-fed router ([`ServiceAuthConfig::HashedTokens`]) never reads it: it takes
/// `auth_required` from the API, which owns the default for every declared server.
pub const DEFAULT_SERVICE_AUTH_REQUIRED: bool = true;

/// Domain prefix of a service token hash: `SHA-256(prefix || salt || token)` (issue 278).
pub const SERVICE_TOKEN_HASH_DOMAIN: &[u8] = b"rvisor-service-token-v1\0";

/// Every API-issued service token reads `rvst_<token_id>.<secret>`.
pub const SERVICE_TOKEN_PREFIX: &[u8] = b"rvst_";

/// Boxed error type returned by streaming HTTP bodies.
pub type RouterError = Box<dyn std::error::Error + Send + Sync>;

/// Fixed lock-free ring buffer capacity for queue-wait latency percentiles.
const QUEUE_WAIT_RING_LEN: usize = 512;

/// Maximum idle HTTP/1.1 keep-alive connections cached per replica.
const MAX_IDLE_H1_PER_REPLICA: usize = 32;

/// Default inbound PROXY v2 + TLS handshake timeout.
const INBOUND_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

// ===========================================================================
// 1. Declarative Configuration & Report Types (Zero Tenant Code!)
// ===========================================================================

/// TLS certificate & private-key source for [`ServiceTlsConfig`].
#[derive(Clone)]
pub enum TlsKeySource {
    /// Local DER-encoded certificate chain and private key (PKCS#8, SEC1, or PKCS#1).
    /// Supports ECDSA P-256, Ed25519, and RSA via `rustls::crypto::ring`.
    LocalDer {
        cert_chain_der: Vec<Vec<u8>>,
        private_key_der: Vec<u8>,
    },
    /// Out-of-process remote TLS 1.3 `CertificateVerify` signing backed by
    /// [`AsyncRemoteSignerPool`]. Private key bytes never enter the router process.
    RemoteSigner {
        cert_chain_der: Vec<Vec<u8>>,
        signer_pool: Arc<AsyncRemoteSignerPool>,
        tenant_id: TenantId,
        hostname: String,
        cert_id: u64,
    },
}

impl fmt::Debug for TlsKeySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalDer {
                cert_chain_der,
                private_key_der,
            } => f
                .debug_struct("LocalDer")
                .field("cert_chain_len", &cert_chain_der.len())
                .field(
                    "private_key_der",
                    &format!("[REDACTED; {} bytes]", private_key_der.len()),
                )
                .finish(),
            Self::RemoteSigner {
                cert_chain_der,
                tenant_id,
                hostname,
                cert_id,
                ..
            } => f
                .debug_struct("RemoteSigner")
                .field("cert_chain_len", &cert_chain_der.len())
                .field("tenant_id", tenant_id)
                .field("hostname", hostname)
                .field("cert_id", cert_id)
                .finish(),
        }
    }
}

/// TLS termination configuration for [`ServiceRouter`].
///
/// Supports both single-certificate termination ([`Self::local_der`] / [`Self::remote_signer`])
/// and multi-certificate SNI selection serving a platform wildcard certificate
/// (`*.<service_domain>`) alongside per-domain custom certificates ([`Self::with_service_domain`]
/// and [`Self::with_custom_domain_cert`]).
#[derive(Clone, Debug)]
pub struct ServiceTlsConfig {
    /// Primary / platform wildcard certificate (`*.<service_domain>`) and key source.
    pub key_source: TlsKeySource,
    /// ALPN protocols advertised in preference order (default: `["h2", "http/1.1"]`).
    pub alpn_protocols: Vec<Vec<u8>>,
    /// Maximum time allowed for an out-of-process remote signature RPC (default: 5s).
    pub remote_sign_timeout: Duration,
    /// Optional platform wildcard service domain (e.g. `"svc.rvisor.local"`).
    /// When set, `key_source` acts as the wildcard certificate for `*.<service_domain>`.
    pub service_domain: Option<String>,
    /// Optional per-domain certificates keyed by custom domain hostname (normalized to
    /// lowercase ASCII on build/lookup). Supports both [`TlsKeySource::LocalDer`] and
    /// [`TlsKeySource::RemoteSigner`].
    pub custom_domain_certs: HashMap<String, TlsKeySource>,
}

impl ServiceTlsConfig {
    /// Build a [`ServiceTlsConfig`] backed by local DER certificate chain + private key.
    pub fn local_der(cert_chain_der: Vec<Vec<u8>>, private_key_der: Vec<u8>) -> Self {
        Self {
            key_source: TlsKeySource::LocalDer {
                cert_chain_der,
                private_key_der,
            },
            alpn_protocols: vec![b"h2".to_vec(), b"http/1.1".to_vec()],
            remote_sign_timeout: Duration::from_secs(5),
            service_domain: None,
            custom_domain_certs: HashMap::new(),
        }
    }

    /// Build a [`ServiceTlsConfig`] backed by an out-of-process [`AsyncRemoteSignerPool`].
    pub fn remote_signer(
        cert_chain_der: Vec<Vec<u8>>,
        signer_pool: Arc<AsyncRemoteSignerPool>,
        tenant_id: TenantId,
        hostname: impl Into<String>,
        cert_id: u64,
    ) -> Self {
        Self {
            key_source: TlsKeySource::RemoteSigner {
                cert_chain_der,
                signer_pool,
                tenant_id,
                hostname: hostname.into(),
                cert_id,
            },
            alpn_protocols: vec![b"h2".to_vec(), b"http/1.1".to_vec()],
            remote_sign_timeout: Duration::from_secs(5),
            service_domain: None,
            custom_domain_certs: HashMap::new(),
        }
    }

    /// Configure the platform wildcard service domain (e.g. `"svc.rvisor.local"`)
    /// served by `self.key_source`.
    pub fn with_service_domain(mut self, service_domain: impl Into<String>) -> Self {
        self.service_domain = Some(service_domain.into());
        self
    }

    /// Attach a per-domain certificate ([`TlsKeySource::LocalDer`] or
    /// [`TlsKeySource::RemoteSigner`]) for a custom tenant domain hostname.
    pub fn with_custom_domain_cert(
        mut self,
        hostname: impl Into<String>,
        key_source: TlsKeySource,
    ) -> Self {
        self.custom_domain_certs.insert(hostname.into(), key_source);
        self
    }
}

/// Declarative edge authentication policy evaluated BEFORE pool selection or scale-from-zero.
///
/// Note: [`Default`] remains [`ServiceAuthConfig::Public`] for low-level router tests;
/// a router started without the API should use [`ServiceAuthConfig::default_for_service`]
/// or [`ServiceAuthConfig::for_service`] ([`DEFAULT_SERVICE_AUTH_REQUIRED`]), and an API-fed
/// router uses [`ServiceAuthConfig::HashedTokens`].
#[derive(Clone, Default)]
pub enum ServiceAuthConfig {
    /// No authentication required.
    #[default]
    Public,
    /// Require `Authorization: Bearer <token>` matching one of the configured secret tokens
    /// via constant-time comparison (`ring::constant_time::verify_slices_are_equal`).
    /// An empty token list fails closed (`401 Unauthorized` for every request).
    BearerTokens(Vec<Vec<u8>>),
    /// The API's hashed tokens and `auth_required`, swapped live by
    /// [`crate::api_client::ServiceAuthFeed`]. Denies everything until the first snapshot
    /// lands and once the current one is older than its `max_age`.
    HashedTokens(Arc<HashedServiceAuth>),
}

impl ServiceAuthConfig {
    /// Build the default authentication policy for a service according to
    /// [`DEFAULT_SERVICE_AUTH_REQUIRED`].
    ///
    /// - When [`DEFAULT_SERVICE_AUTH_REQUIRED`] is `true`, returns
    ///   [`ServiceAuthConfig::BearerTokens`]. If `tokens` is empty, every request fails
    ///   closed with `401 Unauthorized` before touching the pool or waking from zero.
    /// - When [`DEFAULT_SERVICE_AUTH_REQUIRED`] is `false`, returns
    ///   [`ServiceAuthConfig::Public`].
    pub fn default_for_service(tokens: Vec<Vec<u8>>) -> Self {
        Self::for_service(None, tokens)
    }

    /// Build the authentication policy for a service with an optional explicit override:
    /// - `None`: defer to [`DEFAULT_SERVICE_AUTH_REQUIRED`].
    /// - `Some(true)`: require bearer-token authentication (`BearerTokens(tokens)`).
    /// - `Some(false)`: allow unauthenticated public traffic (`Public`).
    pub fn for_service(auth_override: Option<bool>, tokens: Vec<Vec<u8>>) -> Self {
        let required = auth_override.unwrap_or(DEFAULT_SERVICE_AUTH_REQUIRED);
        if required {
            Self::BearerTokens(tokens)
        } else {
            Self::Public
        }
    }

    /// `false` only for [`Self::Public`]; the other modes may refuse a request.
    pub fn requires_auth(&self) -> bool {
        !matches!(self, Self::Public)
    }

    /// The check a request passes before it may touch the pool or wake a replica.
    pub fn allows(&self, headers: &http::HeaderMap) -> bool {
        match self {
            Self::Public => true,
            Self::BearerTokens(tokens) => {
                let Some(candidate) = bearer_credential(headers) else {
                    return false;
                };
                let mut matched = false;
                for expected in tokens {
                    #[allow(deprecated)]
                    if ring::constant_time::verify_slices_are_equal(candidate, expected).is_ok() {
                        matched = true;
                    }
                }
                matched
            }
            Self::HashedTokens(auth) => auth.allows(bearer_credential(headers), Instant::now()),
        }
    }
}

impl fmt::Debug for ServiceAuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Public => write!(f, "Public"),
            Self::BearerTokens(tokens) => {
                write!(f, "BearerTokens([REDACTED; {} token(s)])", tokens.len())
            }
            Self::HashedTokens(_) => write!(f, "HashedTokens"),
        }
    }
}

/// One service token as the API publishes it: an id, a salt and a hash, never the token.
#[derive(Clone, Eq, PartialEq)]
pub struct HashedServiceToken {
    pub token_id: String,
    pub salt: [u8; 16],
    pub hash: [u8; 32],
}

impl fmt::Debug for HashedServiceToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HashedServiceToken")
            .field("token_id", &self.token_id)
            .finish_non_exhaustive()
    }
}

/// The API's auth answer for one service, valid for `max_age` after `fetched_at`.
#[derive(Clone, Debug)]
pub struct ServiceAuthSnapshot {
    pub auth_required: bool,
    pub tokens: Vec<HashedServiceToken>,
    /// When the fetch that produced this snapshot started, on this process's monotonic clock.
    pub fetched_at: Instant,
    pub max_age: Duration,
}

struct InstalledSnapshot {
    auth_required: bool,
    tokens: HashMap<String, ([u8; 16], [u8; 32])>,
    deny_after: Instant,
}

/// Live, swappable state behind [`ServiceAuthConfig::HashedTokens`]. Starts empty: deny all.
pub struct HashedServiceAuth {
    current: RwLock<Option<InstalledSnapshot>>,
    version: watch::Sender<u64>,
}

impl Default for HashedServiceAuth {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for HashedServiceAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.current.read().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("HashedServiceAuth")
            .field("installed", &guard.is_some())
            .field("tokens", &guard.as_ref().map_or(0, |s| s.tokens.len()))
            .finish()
    }
}

impl HashedServiceAuth {
    pub fn new() -> Self {
        let (version, _) = watch::channel(0u64);
        Self {
            current: RwLock::new(None),
            version,
        }
    }

    /// Replace the current snapshot and notify any active WebSocket watchers.
    pub fn install(&self, snapshot: ServiceAuthSnapshot) {
        let installed = InstalledSnapshot {
            auth_required: snapshot.auth_required,
            tokens: snapshot
                .tokens
                .into_iter()
                .map(|t| (t.token_id, (t.salt, t.hash)))
                .collect(),
            deny_after: snapshot.fetched_at + snapshot.max_age,
        };
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = Some(installed);
        self.version.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// Drop the current snapshot: every request is denied until the next [`Self::install`].
    pub fn clear(&self) {
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = None;
        self.version.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// Issue 278: accept iff a fresh snapshot says the service is public, or `bearer` is
    /// `rvst_<token_id>.<secret>` and `SHA-256(domain || salt || bearer)` equals that id's hash.
    pub fn allows(&self, bearer: Option<&[u8]>, now: Instant) -> bool {
        let guard = self.current.read().unwrap_or_else(|e| e.into_inner());
        let Some(snap) = guard.as_ref() else {
            return false;
        };
        if now >= snap.deny_after {
            return false;
        }
        if !snap.auth_required {
            return true;
        }
        verify_bearer_against_snapshot(snap, bearer).is_some()
    }

    /// Authenticate a request and return a non-secret authorization witness for long-lived
    /// connections (WebSockets): `Some(None)` if admitted because `auth_required == false`,
    /// `Some(Some((token_id, hash)))` if admitted via a matching token, or `None` if denied.
    pub fn authenticate(
        &self,
        bearer: Option<&[u8]>,
        now: Instant,
    ) -> Option<Option<(String, [u8; 32])>> {
        let guard = self.current.read().unwrap_or_else(|e| e.into_inner());
        let snap = guard.as_ref()?;
        if now >= snap.deny_after {
            return None;
        }
        if !snap.auth_required {
            return Some(None);
        }
        let (token_id, hash) = verify_bearer_against_snapshot(snap, bearer)?;
        Some(Some((token_id.to_owned(), hash)))
    }

    /// Check whether a non-secret authorization witness captured at connection admission is
    /// still authorized at `now`. Returns `Some(deny_after)` if still valid, or `None` if
    /// the token was revoked, `auth_required` flipped to `true` for a `None` witness, or
    /// the snapshot is missing or expired.
    pub fn witness_valid_until(
        &self,
        witness: &Option<(String, [u8; 32])>,
        now: Instant,
    ) -> Option<Instant> {
        let guard = self.current.read().unwrap_or_else(|e| e.into_inner());
        let snap = guard.as_ref()?;
        if now >= snap.deny_after {
            return None;
        }
        if !snap.auth_required {
            return Some(snap.deny_after);
        }
        let (token_id, expected_hash) = witness.as_ref()?;
        let (_, current_hash) = snap.tokens.get(token_id)?;
        #[allow(deprecated)]
        if ring::constant_time::verify_slices_are_equal(current_hash, expected_hash).is_ok() {
            Some(snap.deny_after)
        } else {
            None
        }
    }

    /// Wait until `witness` is no longer authorized — waking immediately when a new snapshot
    /// revokes the token, flips `auth_required` to `true` for an unauthenticated witness, or
    /// clears the snapshot, or when `deny_after` elapses without a refresh.
    pub async fn wait_until_revoked(&self, witness: Option<(String, [u8; 32])>) {
        let mut rx = self.version.subscribe();
        loop {
            // Mark the current version as seen BEFORE reading `self.current` so any
            // `install`/`clear` racing with `witness_valid_until` wakes `rx.changed()`.
            let _ = *rx.borrow_and_update();
            let Some(deny_after) = self.witness_valid_until(&witness, Instant::now()) else {
                return;
            };
            let deadline = tokio::time::Instant::from_std(deny_after);
            match race_biased(rx.changed(), tokio::time::sleep_until(deadline)).await {
                Either::Left(Ok(())) => {
                    // Snapshot updated; re-evaluate witness on the next iteration.
                }
                Either::Left(Err(_)) => {
                    // Sender dropped; fail closed.
                    return;
                }
                Either::Right(()) => {
                    // `deny_after` elapsed; loop to re-check in case a refresh raced.
                }
            }
        }
    }
}

fn verify_bearer_against_snapshot<'a>(
    snap: &InstalledSnapshot,
    bearer: Option<&'a [u8]>,
) -> Option<(&'a str, [u8; 32])> {
    let token = bearer?;
    let token_id = parse_service_token_id(token)?;
    let (salt, expected) = snap.tokens.get(token_id)?;
    let computed = service_token_hash(salt, token);
    #[allow(deprecated)]
    if ring::constant_time::verify_slices_are_equal(&computed, expected).is_ok() {
        Some((token_id, *expected))
    } else {
        None
    }
}

/// The `<token_id>` of `rvst_<token_id>.<secret>`, both parts non-empty.
fn parse_service_token_id(token: &[u8]) -> Option<&str> {
    let rest = token.strip_prefix(SERVICE_TOKEN_PREFIX)?;
    let dot = rest.iter().position(|&b| b == b'.')?;
    let (id, secret) = (&rest[..dot], &rest[dot + 1..]);
    if id.is_empty() || secret.is_empty() {
        return None;
    }
    std::str::from_utf8(id).ok()
}

/// `SHA-256(SERVICE_TOKEN_HASH_DOMAIN || salt || token)` over the whole presented token.
pub fn service_token_hash(salt: &[u8; 16], token: &[u8]) -> [u8; 32] {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(SERVICE_TOKEN_HASH_DOMAIN);
    ctx.update(salt);
    ctx.update(token);
    let mut out = [0u8; 32];
    out.copy_from_slice(ctx.finish().as_ref());
    out
}

/// Strictly declarative configuration for a per-service tenant-boundary [`ServiceRouter`].
#[derive(Clone)]
pub struct ServiceRouterConfig {
    pub service_id: String,
    pub tenant_id: TenantId,
    pub listen_addr: SocketAddr,
    /// Number of dedicated Tokio worker threads for this router instance (default: `1`).
    pub worker_threads: usize,
    /// Optional TLS termination configuration (`None` = cleartext HTTP/1.1 + h2c).
    pub tls: Option<ServiceTlsConfig>,
    /// Decode inbound HAProxy PROXY protocol v2 preamble before TLS/HTTP parsing.
    pub expect_proxy_v2: bool,
    /// Anti-spoofing `X-Forwarded-For` + RFC 7239 `Forwarded` (+ optional upstream PROXY v2).
    pub client_ip_forwarding: ClientIpForwardingConfig,
    /// Authentication gate evaluated before touching the pool or scale-from-zero.
    pub auth: ServiceAuthConfig,
    /// Where this router learns which hostnames are its service's (Issue #210).
    /// When set, both TLS SNI certificate selection and HTTP `Host` / `:authority`
    /// dispatch require the directory to resolve the hostname to this `service_id` and
    /// `tenant_id`, and fail closed on unknown, unverified and revoked hosts. In production
    /// this is [`crate::api_client::ApiIngressDirectory`], so the router's view is the API's
    /// `/v1/ingress/lookup` answer and cannot disagree with it. When the router's pool was
    /// adopted by [`crate::api_client::ApiIngressDirectory::adopt_service_pool`], lookups
    /// reconcile that same pool directly; if a separate pool was passed, hold settings are
    /// copied onto it on every request.
    pub service_hosts: Option<Arc<dyn IngressDirectory>>,
    /// Default graceful drain timeout for replica scale-down and router shutdown (default: 30s).
    pub drain_timeout: Duration,
    /// Upstream TCP connect + handshake timeout per replica (default: 3s).
    pub upstream_connect_timeout: Duration,
    /// When `true`, always use HTTP/2 prior knowledge (`h2c`) to upstream replicas (except for
    /// WebSocket upgrades, which always use HTTP/1.1). When `false`, mirrors client protocol
    /// (`HTTP/2` -> `h2c` with automatic fallback to HTTP/1.1; `HTTP/1.1` -> HTTP/1.1 keep-alive).
    pub upstream_h2_prior_knowledge: bool,
    /// Optional per-request/per-stream scale-from-zero hold coordinator and wakeup hook.
    pub scale_from_zero: Option<(Arc<ScaleFromZeroCoordinator>, Arc<dyn ReplicaWakeup>)>,
    /// Optional periodic load reporter stopped and joined when the router shuts down or drops.
    pub load_reporter: Option<Arc<crate::load_report::LoadReporter>>,
    /// Freshness TTL for [`BalancingPolicy::LeastLoadedReported`] scores before falling back
    /// to [`BalancingPolicy::LeastInFlight`] (default: 30s).
    pub load_ttl: Duration,
    /// Directory lookups this router may start per second for hosts the directory has not
    /// cached; the burst is the same number (default: 50; [`ServiceRouter::start`] refuses 0).
    /// Hosts that last resolved to this service get a second budget of the same size, so a
    /// flood of other hosts cannot starve their refresh. Over budget an uncached host is
    /// refused without a lookup: `503` with `Retry-After`, or no certificate over TLS.
    /// Concurrent misses for one host share one lookup and its result, waiting at most 1 s.
    pub host_lookups_per_sec: u32,
    /// Hostnames seeded into the router's known-host set at startup (for example this service's
    /// generated URL and verified custom domains). Seeded hosts still verify against
    /// [`Self::service_hosts`] on first lookup and are evicted if rejected, but their initial
    /// lookup draws on the known-host budget so a cold-start flood of junk hostnames cannot
    /// delay them. Normalized, deduplicated, and capped at 64 entries.
    pub known_hosts: Vec<String>,
}

impl ServiceRouterConfig {
    /// Apply [`ServiceAuthConfig::default_for_service`] (governed by
    /// [`DEFAULT_SERVICE_AUTH_REQUIRED`]) to this router configuration.
    pub fn with_default_service_auth(mut self, tokens: Vec<Vec<u8>>) -> Self {
        self.auth = ServiceAuthConfig::default_for_service(tokens);
        self
    }

    /// Apply [`ServiceAuthConfig::for_service`] with an optional explicit auth override
    /// (`None` falls back to [`DEFAULT_SERVICE_AUTH_REQUIRED`]).
    pub fn with_service_auth(mut self, auth_override: Option<bool>, tokens: Vec<Vec<u8>>) -> Self {
        self.auth = ServiceAuthConfig::for_service(auth_override, tokens);
        self
    }

    /// Check TLS SNI and HTTP `Host` against `directory` (see [`Self::service_hosts`]).
    pub fn with_service_hosts(mut self, directory: Arc<dyn IngressDirectory>) -> Self {
        self.service_hosts = Some(directory);
        self
    }

    /// Seed hostnames into the router's known-host lookup budget at startup
    /// (see [`Self::known_hosts`]).
    pub fn with_known_hosts<I, S>(mut self, hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.known_hosts = hosts.into_iter().map(Into::into).collect();
        self
    }
}

impl Default for ServiceRouterConfig {
    fn default() -> Self {
        Self {
            service_id: "default".to_owned(),
            tenant_id: 0,
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            worker_threads: 1,
            tls: None,
            expect_proxy_v2: false,
            client_ip_forwarding: ClientIpForwardingConfig::default(),
            auth: ServiceAuthConfig::Public,
            service_hosts: None,
            drain_timeout: Duration::from_secs(30),
            upstream_connect_timeout: Duration::from_secs(3),
            upstream_h2_prior_knowledge: false,
            scale_from_zero: None,
            load_reporter: None,
            load_ttl: Duration::from_secs(30),
            host_lookups_per_sec: 50,
            known_hosts: Vec::new(),
        }
    }
}

impl fmt::Debug for ServiceRouterConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceRouterConfig")
            .field("service_id", &self.service_id)
            .field("tenant_id", &self.tenant_id)
            .field("listen_addr", &self.listen_addr)
            .field("worker_threads", &self.worker_threads)
            .field("tls", &self.tls)
            .field("expect_proxy_v2", &self.expect_proxy_v2)
            .field("client_ip_forwarding", &self.client_ip_forwarding)
            .field("auth", &self.auth)
            .field("service_hosts", &self.service_hosts.is_some())
            .field("drain_timeout", &self.drain_timeout)
            .field("upstream_connect_timeout", &self.upstream_connect_timeout)
            .field(
                "upstream_h2_prior_knowledge",
                &self.upstream_h2_prior_knowledge,
            )
            .field("scale_from_zero_enabled", &self.scale_from_zero.is_some())
            .field("load_reporter_enabled", &self.load_reporter.is_some())
            .field("load_ttl", &self.load_ttl)
            .field("host_lookups_per_sec", &self.host_lookups_per_sec)
            .field("known_hosts", &self.known_hosts)
            .finish()
    }
}

/// Live autoscaler and observability signals exported by [`ServiceRouter::signals`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ServiceAutoscalerSignals {
    pub service_id: String,
    pub in_flight_requests: u64,
    pub held_requests: u64,
    pub held_total: u64,
    pub held_served: u64,
    pub held_timed_out: u64,
    pub held_rejected: u64,
    pub held_wake_failed: u64,
    /// Dropped while held, before any of the outcomes above (client went away).
    pub held_abandoned: u64,
    pub active_connections: u64,
    pub ready_replicas: usize,
    pub draining_replicas: usize,
    pub total_requests: u64,
    pub rejected_auth: u64,
    pub rejected_503: u64,
    pub queue_wait_p50_us: u64,
    pub queue_wait_p99_us: u64,
}

/// Result returned by [`ServiceRouter::drain_and_shutdown`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouterDrainReport {
    pub service_id: String,
    pub drained_gracefully: usize,
    pub forcibly_reset: usize,
    pub elapsed: Duration,
}

// ===========================================================================
// 2. Zero-Proc-Macro Async Utility & Cancellation Primitives
// ===========================================================================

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

/// Per-request / per-stream cancellation primitive woken immediately on replica or router drain timeout.
struct DrainCancelToken {
    cancelled: AtomicBool,
    waker: Mutex<Option<Waker>>,
    notify: Notify,
}

impl DrainCancelToken {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            waker: Mutex::new(None),
            notify: Notify::new(),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(w) = self.waker.lock().unwrap().take() {
            w.wake();
        }
        self.notify.notify_waiters();
    }

    fn register_waker(&self, waker: &Waker) {
        let mut slot = self.waker.lock().unwrap();
        match slot.as_mut() {
            Some(existing) if existing.will_wake(waker) => {}
            _ => *slot = Some(waker.clone()),
        }
    }

    async fn cancelled(&self) {
        let notified = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

/// Lock-free fixed-size ring buffer recording replica-acquire / scale-from-zero queue wait times.
struct QueueWaitTracker {
    samples: Box<[AtomicU64; QUEUE_WAIT_RING_LEN]>,
    cursor: AtomicUsize,
    count: AtomicU64,
}

impl QueueWaitTracker {
    fn new() -> Self {
        let vec: Vec<AtomicU64> = (0..QUEUE_WAIT_RING_LEN)
            .map(|_| AtomicU64::new(0))
            .collect();
        let samples: Box<[AtomicU64; QUEUE_WAIT_RING_LEN]> = vec
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!());
        Self {
            samples,
            cursor: AtomicUsize::new(0),
            count: AtomicU64::new(0),
        }
    }

    fn record_us(&self, wait_us: u64) {
        let idx = self.cursor.fetch_add(1, Ordering::Relaxed) % QUEUE_WAIT_RING_LEN;
        self.samples[idx].store(wait_us, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
    }

    fn percentiles_us(&self) -> (u64, u64) {
        let n = (self.count.load(Ordering::Relaxed) as usize).min(QUEUE_WAIT_RING_LEN);
        if n == 0 {
            return (0, 0);
        }
        let mut vals = Vec::with_capacity(n);
        for i in 0..n {
            vals.push(self.samples[i].load(Ordering::Relaxed));
        }
        vals.sort_unstable();
        let p50 = vals[n / 2];
        let p99_idx = ((n as f64) * 0.99).ceil() as usize;
        let p99 = vals[p99_idx.saturating_sub(1).min(n - 1)];
        (p50, p99)
    }
}

// ===========================================================================
// 3. TLS ServerConfig Builder (Local DER + Out-of-Process AsyncRemoteSignerPool
//    + Multi-Certificate Wildcard & Custom-Domain SNI Resolution)
// ===========================================================================

fn build_rustls_server_config(
    tls_cfg: &ServiceTlsConfig,
    service_id: &str,
    tenant_id: TenantId,
    service_hosts: Option<Arc<dyn IngressDirectory>>,
) -> io::Result<(Arc<ServerConfig>, Arc<ServiceCertResolver>)> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let alpn = if tls_cfg.alpn_protocols.is_empty() {
        vec![b"h2".to_vec(), b"http/1.1".to_vec()]
    } else {
        tls_cfg.alpn_protocols.clone()
    };

    let (default_cert, _default_cert_id) = build_certified_key(
        provider.as_ref(),
        &tls_cfg.key_source,
        tls_cfg.remote_sign_timeout,
    )?;

    let normalized_service_domain = match &tls_cfg.service_domain {
        Some(raw) => Some(normalize_service_domain(raw).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("tls service_domain: {e}"),
            )
        })?),
        None => None,
    };

    let mut custom_certs = HashMap::with_capacity(tls_cfg.custom_domain_certs.len());
    for (raw_host, ks) in &tls_cfg.custom_domain_certs {
        let norm_host = normalize_dns_hostname(raw_host).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("tls custom domain `{raw_host}`: {e}"),
            )
        })?;
        let (certified_key, cert_id) =
            build_certified_key(provider.as_ref(), ks, tls_cfg.remote_sign_timeout)?;
        custom_certs.insert(
            norm_host,
            StoredDomainCert {
                cert_id,
                certified_key,
            },
        );
    }

    let any_remote_signer = matches!(tls_cfg.key_source, TlsKeySource::RemoteSigner { .. })
        || tls_cfg
            .custom_domain_certs
            .values()
            .any(|ks| matches!(ks, TlsKeySource::RemoteSigner { .. }));

    let resolver = Arc::new(ServiceCertResolver {
        provider: Arc::clone(&provider),
        remote_sign_timeout: tls_cfg.remote_sign_timeout,
        service_id: service_id.to_owned(),
        tenant_id,
        service_domain: normalized_service_domain,
        service_hosts,
        default_cert,
        custom_certs: RwLock::new(custom_certs),
    });

    // Remote signing pool strictly enforces RFC 8446 §4.4.3 TLS 1.3 CertificateVerify prefix.
    let versions: &[&rustls::SupportedProtocolVersion] = if any_remote_signer {
        &[&rustls::version::TLS13]
    } else {
        &[&rustls::version::TLS13, &rustls::version::TLS12]
    };

    let mut server_cfg = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("tls cfg: {e}")))?
        .with_no_client_auth()
        .with_cert_resolver(Arc::clone(&resolver) as Arc<dyn ResolvesServerCert>);

    server_cfg.alpn_protocols = alpn;
    server_cfg.send_tls13_tickets = 0;
    Ok((Arc::new(server_cfg), resolver))
}

fn build_certified_key(
    provider: &rustls::crypto::CryptoProvider,
    key_source: &TlsKeySource,
    remote_sign_timeout: Duration,
) -> io::Result<(Arc<CertifiedKey>, Option<u64>)> {
    match key_source {
        TlsKeySource::LocalDer {
            cert_chain_der,
            private_key_der,
        } => {
            if cert_chain_der.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "empty TLS certificate chain",
                ));
            }
            let certs: Vec<CertificateDer<'static>> = cert_chain_der
                .iter()
                .map(|c| CertificateDer::from(c.clone()))
                .collect();
            let key_der = load_private_key_der(provider, private_key_der)?;
            let signing_key = provider
                .key_provider
                .load_private_key(key_der)
                .map_err(|e| {
                    io::Error::new(io::ErrorKind::InvalidInput, format!("tls key: {e}"))
                })?;
            let certified = CertifiedKey::new(certs, signing_key);
            certified.end_entity_cert().map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("tls cert: {e}"))
            })?;
            if let Err(rustls::Error::InconsistentKeys(rustls::InconsistentKeys::KeyMismatch)) =
                certified.keys_match()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "TLS certificate public key does not match private key",
                ));
            }
            Ok((Arc::new(certified), None))
        }
        TlsKeySource::RemoteSigner {
            cert_chain_der,
            signer_pool,
            tenant_id,
            hostname,
            cert_id,
        } => {
            if cert_chain_der.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "empty TLS certificate chain for remote signer",
                ));
            }
            let certs: Vec<CertificateDer<'static>> = cert_chain_der
                .iter()
                .map(|c| CertificateDer::from(c.clone()))
                .collect();
            let scheme = detect_remote_sign_scheme(&cert_chain_der[0]);
            let signing_key = Arc::new(RemotePoolSigningKey {
                pool: Arc::clone(signer_pool),
                tenant_id: *tenant_id,
                hostname: hostname.clone(),
                cert_id: *cert_id,
                scheme,
                timeout: remote_sign_timeout,
            });
            Ok((
                Arc::new(CertifiedKey::new(certs, signing_key)),
                Some(*cert_id),
            ))
        }
    }
}

fn load_private_key_der(
    provider: &rustls::crypto::CryptoProvider,
    der: &[u8],
) -> io::Result<PrivateKeyDer<'static>> {
    let pkcs8 = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der.to_vec()));
    if provider
        .key_provider
        .load_private_key(pkcs8.clone_key())
        .is_ok()
    {
        return Ok(pkcs8);
    }
    let sec1 = PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(der.to_vec()));
    if provider
        .key_provider
        .load_private_key(sec1.clone_key())
        .is_ok()
    {
        return Ok(sec1);
    }
    let pkcs1 = PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(der.to_vec()));
    if provider
        .key_provider
        .load_private_key(pkcs1.clone_key())
        .is_ok()
    {
        return Ok(pkcs1);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "unsupported or invalid DER private key (expected PKCS#8, SEC1, or PKCS#1)",
    ))
}

/// Inspect leaf X.509 DER bytes to identify the P-256, P-384 or Ed25519 remote signing scheme.
fn detect_remote_sign_scheme(leaf_cert_der: &[u8]) -> RemoteSignScheme {
    // prime256v1 OID (1.2.840.10045.3.1.7): 06 08 2a 86 48 ce 3d 03 01 07
    const OID_P256: &[u8] = &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
    // secp384r1 OID (1.3.132.0.34): 06 05 2b 81 04 00 22
    const OID_P384: &[u8] = &[0x06, 0x05, 0x2b, 0x81, 0x04, 0x00, 0x22];
    // id-Ed25519 OID (1.3.101.112): 06 03 2b 65 70
    const OID_ED25519: &[u8] = &[0x06, 0x03, 0x2b, 0x65, 0x70];

    if leaf_cert_der.windows(OID_P256.len()).any(|w| w == OID_P256) {
        RemoteSignScheme::EcdsaP256Sha256
    } else if leaf_cert_der.windows(OID_P384.len()).any(|w| w == OID_P384) {
        RemoteSignScheme::EcdsaP384Sha384
    } else if leaf_cert_der
        .windows(OID_ED25519.len())
        .any(|w| w == OID_ED25519)
    {
        RemoteSignScheme::Ed25519
    } else {
        RemoteSignScheme::EcdsaP256Sha256
    }
}

struct StoredDomainCert {
    cert_id: Option<u64>,
    certified_key: Arc<CertifiedKey>,
}

struct ServiceCertResolver {
    provider: Arc<rustls::crypto::CryptoProvider>,
    remote_sign_timeout: Duration,
    service_id: String,
    tenant_id: TenantId,
    service_domain: Option<String>,
    service_hosts: Option<Arc<dyn IngressDirectory>>,
    default_cert: Arc<CertifiedKey>,
    custom_certs: RwLock<HashMap<String, StoredDomainCert>>,
}

impl fmt::Debug for ServiceCertResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let custom_count = self.custom_certs.read().unwrap().len();
        f.debug_struct("ServiceCertResolver")
            .field("service_id", &self.service_id)
            .field("service_domain", &self.service_domain)
            .field("has_service_hosts", &self.service_hosts.is_some())
            .field("custom_cert_count", &custom_count)
            .finish()
    }
}

impl ServiceCertResolver {
    fn upsert_custom_cert(&self, hostname: &str, key_source: &TlsKeySource) -> io::Result<()> {
        let norm_host = normalize_dns_hostname(hostname).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid custom domain `{hostname}`: {e}"),
            )
        })?;
        let (certified_key, cert_id) =
            build_certified_key(self.provider.as_ref(), key_source, self.remote_sign_timeout)?;
        self.custom_certs.write().unwrap().insert(
            norm_host,
            StoredDomainCert {
                cert_id,
                certified_key,
            },
        );
        Ok(())
    }

    fn remove_custom_cert(&self, hostname: &str) -> bool {
        let Ok(norm_host) = normalize_dns_hostname(hostname) else {
            return false;
        };
        self.custom_certs
            .write()
            .unwrap()
            .remove(&norm_host)
            .is_some()
    }
}

impl ResolvesServerCert for ServiceCertResolver {
    fn resolve(&self, client_hello: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        // 1. Directory-backed mode (Issue #210): fail closed on missing SNI and on unknown,
        //    unverified, revoked or foreign hosts.
        if let Some(ref hosts) = self.service_hosts {
            let norm_sni = normalize_dns_hostname(client_hello.server_name()?).ok()?;
            let resolved =
                resolve_service_host(hosts.as_ref(), &self.service_id, self.tenant_id, &norm_sni)
                    .ok()?;
            if !resolved.is_custom_domain {
                if let Some(ref svc_domain) = self.service_domain
                    && !matches_wildcard_service_domain(&norm_sni, svc_domain)
                {
                    return None;
                }
                return Some(Arc::clone(&self.default_cert));
            }
            // A custom domain serves its own cert, never the wildcard.
            let guard = self.custom_certs.read().unwrap();
            let stored = guard.get(&norm_sni)?;
            if let (Some(stored_id), Some(expected_id)) = (stored.cert_id, resolved.cert_id)
                && stored_id != expected_id
            {
                return None;
            }
            return Some(Arc::clone(&stored.certified_key));
        }

        // 2. Multi-certificate SNI mode without a directory (wildcard domain + custom certs).
        let custom_guard = self.custom_certs.read().unwrap();
        let has_custom = !custom_guard.is_empty();
        if self.service_domain.is_some() || has_custom {
            let sni = client_hello.server_name()?;
            let norm_sni = normalize_dns_hostname(sni).ok()?;
            if let Some(stored) = custom_guard.get(&norm_sni) {
                return Some(Arc::clone(&stored.certified_key));
            }
            drop(custom_guard);
            if let Some(ref svc_domain) = self.service_domain {
                if matches_wildcard_service_domain(&norm_sni, svc_domain) {
                    return Some(Arc::clone(&self.default_cert));
                }
                return None;
            }
            return Some(Arc::clone(&self.default_cert));
        }
        drop(custom_guard);

        // 3. Legacy single-certificate mode (backward compatible with local_der / remote_signer).
        Some(Arc::clone(&self.default_cert))
    }
}

struct RemotePoolSigningKey {
    pool: Arc<AsyncRemoteSignerPool>,
    tenant_id: TenantId,
    hostname: String,
    cert_id: u64,
    scheme: RemoteSignScheme,
    timeout: Duration,
}

impl fmt::Debug for RemotePoolSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemotePoolSigningKey")
            .field("tenant_id", &self.tenant_id)
            .field("hostname", &self.hostname)
            .field("cert_id", &self.cert_id)
            .field("scheme", &self.scheme)
            .finish()
    }
}

impl SigningKey for RemotePoolSigningKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        let rustls_scheme = rustls_sign_scheme(self.scheme);
        if offered.contains(&rustls_scheme) {
            Some(Box::new(RemotePoolSigner {
                pool: Arc::clone(&self.pool),
                tenant_id: self.tenant_id,
                hostname: self.hostname.clone(),
                cert_id: self.cert_id,
                scheme: self.scheme,
                rustls_scheme,
                timeout: self.timeout,
            }))
        } else {
            None
        }
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        match self.scheme {
            RemoteSignScheme::EcdsaP256Sha256 | RemoteSignScheme::EcdsaP384Sha384 => {
                SignatureAlgorithm::ECDSA
            }
            RemoteSignScheme::Ed25519 => SignatureAlgorithm::ED25519,
        }
    }
}

fn rustls_sign_scheme(scheme: RemoteSignScheme) -> SignatureScheme {
    match scheme {
        RemoteSignScheme::EcdsaP256Sha256 => SignatureScheme::ECDSA_NISTP256_SHA256,
        RemoteSignScheme::EcdsaP384Sha384 => SignatureScheme::ECDSA_NISTP384_SHA384,
        RemoteSignScheme::Ed25519 => SignatureScheme::ED25519,
    }
}

struct RemotePoolSigner {
    pool: Arc<AsyncRemoteSignerPool>,
    tenant_id: TenantId,
    hostname: String,
    cert_id: u64,
    scheme: RemoteSignScheme,
    rustls_scheme: SignatureScheme,
    timeout: Duration,
}

impl fmt::Debug for RemotePoolSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemotePoolSigner")
            .field("tenant_id", &self.tenant_id)
            .field("hostname", &self.hostname)
            .field("cert_id", &self.cert_id)
            .field("scheme", &self.scheme)
            .finish()
    }
}

impl Signer for RemotePoolSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        let ticket = self
            .pool
            .submit(SignRequest {
                hostname: self.hostname.clone(),
                tenant_id: self.tenant_id,
                cert_id: self.cert_id,
                scheme: self.scheme,
                payload: message.to_vec(),
            })
            .map_err(|e| rustls::Error::General(format!("remote signer submit: {e}")))?;

        let wait_result = match tokio::runtime::Handle::try_current() {
            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| ticket.recv_timeout(self.timeout))
            }
            _ => ticket.recv_timeout(self.timeout),
        };
        wait_result.map_err(|e| rustls::Error::General(format!("remote signer await: {e}")))
    }

    fn scheme(&self) -> SignatureScheme {
        self.rustls_scheme
    }
}

// ===========================================================================
// 4. Async PROXY Protocol v2 Reader
// ===========================================================================

async fn read_proxy_v2_async(stream: &mut TcpStream) -> io::Result<ProxyV2Header> {
    let mut fixed = [0u8; 16];
    stream.read_exact(&mut fixed).await?;
    if fixed[0..12] != PROXY_V2_SIGNATURE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid PROXY v2 signature",
        ));
    }
    let payload_len = u16::from_be_bytes([fixed[14], fixed[15]]) as usize;
    if payload_len > 4096 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "PROXY v2 header exceeds 4096-byte limit",
        ));
    }
    let mut full = Vec::with_capacity(16 + payload_len);
    full.extend_from_slice(&fixed);
    if payload_len > 0 {
        let mut payload = vec![0u8; payload_len];
        stream.read_exact(&mut payload).await?;
        full.extend_from_slice(&payload);
    }
    ProxyV2Header::decode(&full)
        .map(|(hdr, _)| hdr)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("PROXY v2: {e:?}")))
}

// ===========================================================================
// 5. Upstream Per-Replica Connection Pool (H2 Multiplexed + H1.1 Keep-Alive)
// ===========================================================================

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
struct ReplicaKey {
    replica_id: JobId,
    addr: SocketAddr,
}

struct ReplicaConnSlot {
    /// Lock-free-read fast slot for the persistent HTTP/2 multiplexed upstream sender.
    h2_fast: RwLock<Option<h2_client::SendRequest<Incoming>>>,
    /// Serializes concurrent cold-connects to the same replica so only 1 H2 TCP conn opens.
    h2_connect_lock: tokio::sync::Mutex<()>,
    /// Cached negative hint when a replica rejects `h2c` prior knowledge (HTTP/1.1-only replica).
    h2_unsupported: AtomicBool,
    /// Idle HTTP/1.1 keep-alive senders ready for reuse.
    h1_idle: Mutex<Vec<h1_client::SendRequest<Incoming>>>,
}

impl ReplicaConnSlot {
    fn new() -> Self {
        Self {
            h2_fast: RwLock::new(None),
            h2_connect_lock: tokio::sync::Mutex::new(()),
            h2_unsupported: AtomicBool::new(false),
            h1_idle: Mutex::new(Vec::new()),
        }
    }
}

struct UpstreamPool {
    connect_timeout: Duration,
    slots: RwLock<HashMap<ReplicaKey, Arc<ReplicaConnSlot>>>,
}

impl UpstreamPool {
    fn new(connect_timeout: Duration) -> Self {
        Self {
            connect_timeout,
            slots: RwLock::new(HashMap::new()),
        }
    }

    fn slot_for(&self, key: ReplicaKey) -> Arc<ReplicaConnSlot> {
        if let Some(slot) = self.slots.read().unwrap().get(&key) {
            return Arc::clone(slot);
        }
        let mut map = self.slots.write().unwrap();
        Arc::clone(
            map.entry(key)
                .or_insert_with(|| Arc::new(ReplicaConnSlot::new())),
        )
    }

    fn evict_replica(&self, replica_id: JobId) {
        let mut map = self.slots.write().unwrap();
        map.retain(|k, _| k.replica_id != replica_id);
    }

    fn evict_all(&self) {
        self.slots.write().unwrap().clear();
    }

    fn is_h2_unsupported(&self, key: ReplicaKey) -> bool {
        self.slots
            .read()
            .unwrap()
            .get(&key)
            .is_some_and(|s| s.h2_unsupported.load(Ordering::Acquire))
    }

    fn mark_h2_unsupported(&self, key: ReplicaKey) {
        let slot = self.slot_for(key);
        slot.h2_unsupported.store(true, Ordering::Release);
    }

    async fn get_h2_sender(&self, key: ReplicaKey) -> io::Result<h2_client::SendRequest<Incoming>> {
        let slot = self.slot_for(key);
        // Hot path: read-lock only (zero async mutex contention across multiplexed streams!).
        {
            let guard = slot.h2_fast.read().unwrap();
            if let Some(ref sender) = *guard
                && !sender.is_closed()
            {
                return Ok(sender.clone());
            }
        }

        // Cold path: serialize TCP connect + H2 handshake per replica.
        let _conn_guard = slot.h2_connect_lock.lock().await;
        {
            let guard = slot.h2_fast.read().unwrap();
            if let Some(ref sender) = *guard
                && !sender.is_closed()
            {
                return Ok(sender.clone());
            }
        }

        let stream = connect_tcp_with_timeout(key.addr, self.connect_timeout).await?;
        let mut builder = h2_client::Builder::new(TokioExecutor::new());
        builder
            .initial_connection_window_size(4 * 1024 * 1024)
            .initial_stream_window_size(1024 * 1024);

        let (sender, conn) = tokio::time::timeout(
            self.connect_timeout,
            builder.handshake(TokioIo::new(stream)),
        )
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "upstream h2 handshake timeout"))?
        .map_err(|e| io::Error::other(format!("upstream h2 handshake: {e}")))?;

        tokio::spawn(async move {
            let _ = conn.await;
        });

        *slot.h2_fast.write().unwrap() = Some(sender.clone());
        Ok(sender)
    }

    fn clear_h2_sender(&self, key: ReplicaKey) {
        if let Some(slot) = self.slots.read().unwrap().get(&key) {
            *slot.h2_fast.write().unwrap() = None;
        }
    }

    async fn checkout_h1_sender(
        &self,
        key: ReplicaKey,
    ) -> io::Result<h1_client::SendRequest<Incoming>> {
        let slot = self.slot_for(key);
        loop {
            let maybe = slot.h1_idle.lock().unwrap().pop();
            let Some(mut sender) = maybe else {
                break;
            };
            if !sender.is_closed() && sender.ready().await.is_ok() {
                return Ok(sender);
            }
        }

        let stream = connect_tcp_with_timeout(key.addr, self.connect_timeout).await?;
        let (sender, conn) = tokio::time::timeout(
            self.connect_timeout,
            h1_client::handshake(TokioIo::new(stream)),
        )
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "upstream h1 handshake timeout"))?
        .map_err(|e| io::Error::other(format!("upstream h1 handshake: {e}")))?;

        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(sender)
    }

    fn return_h1(&self, key: ReplicaKey, sender: h1_client::SendRequest<Incoming>) {
        if sender.is_closed() {
            return;
        }
        if let Some(slot) = self.slots.read().unwrap().get(&key) {
            let mut idle = slot.h1_idle.lock().unwrap();
            if idle.len() < MAX_IDLE_H1_PER_REPLICA {
                idle.push(sender);
            }
        }
    }
}

async fn connect_tcp_with_timeout(addr: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    let stream = tokio::time::timeout(timeout, TcpStream::connect(addr))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "upstream connect timeout"))??;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

// ===========================================================================
// 6. Active Request / Stream / WebSocket Tracking + Streaming Tracked Body
// ===========================================================================

struct ActiveItem {
    replica_id: JobId,
    cancel: Arc<DrainCancelToken>,
}

struct ActiveRegistry {
    next_id: AtomicU64,
    items: Mutex<HashMap<u64, ActiveItem>>,
    cv: Condvar,
    notify: Notify,
}

impl ActiveRegistry {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            items: Mutex::new(HashMap::new()),
            cv: Condvar::new(),
            notify: Notify::new(),
        }
    }

    fn register(self: &Arc<Self>, replica_id: JobId) -> (ActiveItemGuard, Arc<DrainCancelToken>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(DrainCancelToken::new());
        self.items.lock().unwrap().insert(
            id,
            ActiveItem {
                replica_id,
                cancel: Arc::clone(&cancel),
            },
        );
        (
            ActiveItemGuard {
                id,
                registry: Arc::clone(self),
            },
            cancel,
        )
    }

    fn total_count(&self) -> usize {
        self.items.lock().unwrap().len()
    }

    fn count_for_replica(&self, replica_id: JobId) -> usize {
        self.items
            .lock()
            .unwrap()
            .values()
            .filter(|i| i.replica_id == replica_id)
            .count()
    }

    fn cancel_replica(&self, replica_id: JobId) -> usize {
        let map = self.items.lock().unwrap();
        let mut count = 0usize;
        for item in map.values() {
            if item.replica_id == replica_id {
                item.cancel.cancel();
                count += 1;
            }
        }
        count
    }

    fn cancel_all(&self) -> usize {
        let map = self.items.lock().unwrap();
        let mut count = 0usize;
        for item in map.values() {
            item.cancel.cancel();
            count += 1;
        }
        count
    }
}

struct ActiveItemGuard {
    id: u64,
    registry: Arc<ActiveRegistry>,
}

impl Drop for ActiveItemGuard {
    fn drop(&mut self) {
        self.registry.items.lock().unwrap().remove(&self.id);
        self.registry.cv.notify_all();
        self.registry.notify.notify_waiters();
    }
}

/// Streaming response body holding the replica's RAII [`InFlightLease`] and [`ActiveItemGuard`]
/// across the ENTIRE response lifetime (including SSE / gRPC / HTTP/2 streaming), without
/// buffering the body and with immediate wakeup on replica or router drain cancellation.
struct TrackedStreamBody {
    inner: Incoming,
    _lease: InFlightLease,
    _item_guard: ActiveItemGuard,
    cancel: Arc<DrainCancelToken>,
    h1_return: Option<(
        ReplicaKey,
        h1_client::SendRequest<Incoming>,
        Arc<UpstreamPool>,
    )>,
}

impl Drop for TrackedStreamBody {
    fn drop(&mut self) {
        if let Some((key, sender, pool)) = self.h1_return.take()
            && self.inner.is_end_stream()
            && !self.cancel.is_cancelled()
        {
            pool.return_h1(key, sender);
        }
    }
}

impl Body for TrackedStreamBody {
    type Data = Bytes;
    type Error = RouterError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if self.cancel.is_cancelled() {
            self.h1_return = None;
            return Poll::Ready(Some(Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "stream cancelled by drain timeout",
            )
            .into())));
        }

        match Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(frame))),
            Poll::Ready(Some(Err(err))) => {
                self.h1_return = None;
                Poll::Ready(Some(Err(Box::new(err))))
            }
            Poll::Ready(None) => {
                if let Some((key, sender, pool)) = self.h1_return.take() {
                    pool.return_h1(key, sender);
                }
                Poll::Ready(None)
            }
            Poll::Pending => {
                self.cancel.register_waker(cx.waker());
                if self.cancel.is_cancelled() {
                    self.h1_return = None;
                    return Poll::Ready(Some(Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        "stream cancelled by drain timeout",
                    )
                    .into())));
                }
                Poll::Pending
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

enum RouterBody {
    Static(Option<Bytes>),
    Stream(Box<TrackedStreamBody>),
}

impl RouterBody {
    fn from_static(bytes: &'static [u8]) -> Self {
        if bytes.is_empty() {
            Self::Static(None)
        } else {
            Self::Static(Some(Bytes::from_static(bytes)))
        }
    }

    fn empty() -> Self {
        Self::Static(None)
    }
}

impl Body for RouterBody {
    type Data = Bytes;
    type Error = RouterError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match &mut *self {
            Self::Static(opt) => Poll::Ready(opt.take().map(|b| Ok(Frame::data(b)))),
            Self::Stream(stream) => Pin::new(stream.as_mut()).poll_frame(cx),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Static(opt) => opt.is_none(),
            Self::Stream(stream) => stream.is_end_stream(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Static(Some(b)) => SizeHint::with_exact(b.len() as u64),
            Self::Static(None) => SizeHint::with_exact(0),
            Self::Stream(stream) => stream.size_hint(),
        }
    }
}

// ===========================================================================
// 7. Shared Router Core & Request Dispatch Pipeline
// ===========================================================================

struct RouterCounters {
    active_connections: AtomicU64,
    held_requests: AtomicU64,
    held_total: AtomicU64,
    held_served: AtomicU64,
    held_timed_out: AtomicU64,
    held_rejected: AtomicU64,
    held_wake_failed: AtomicU64,
    held_abandoned: AtomicU64,
    total_requests: AtomicU64,
    rejected_auth: AtomicU64,
    rejected_503: AtomicU64,
    queue_wait: QueueWaitTracker,
}

impl RouterCounters {
    fn new() -> Self {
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

struct RouterCore {
    config: ServiceRouterConfig,
    pool: Arc<ServicePool>,
    upstream: Arc<UpstreamPool>,
    active: Arc<ActiveRegistry>,
    counters: RouterCounters,
}

#[derive(Clone)]
struct ConnMeta {
    client_addr: SocketAddr,
    original_dst: SocketAddr,
    authority: Option<String>,
    proto: &'static str,
}

struct ActiveConnGuard {
    core: Arc<RouterCore>,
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
    outcome: &'a AtomicU64,
}

impl Drop for HeldRequestGuard<'_> {
    fn drop(&mut self) {
        self.outcome.fetch_add(1, Ordering::AcqRel);
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

type WsAuthWatch = (Arc<HashedServiceAuth>, Option<(String, [u8; 32])>);

impl RouterCore {
    async fn handle_request(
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

        // 2. Build RequestContext lazily (zero header allocations unless BoundedConsistentHash needs them).
        let ctx = build_request_context(&self.pool, meta.client_addr, req.headers());

        // 3. Acquire an eligible replica via ServicePool (with optional per-request/stream scale-from-zero hold).
        let acquire_start = Instant::now();
        let lease = match self.acquire_replica_or_hold(&req, &ctx).await {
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

        // 4. Register active stream/request BEFORE connecting upstream so replica/router drain sees it immediately.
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
        req: &Request<Incoming>,
        ctx: &RequestContext,
    ) -> Result<InFlightLease, (StatusCode, Option<u64>, &'static str)> {
        let load_ttl = Some(self.config.load_ttl);
        if let Some(lease) = self.pool.acquire_replica_with_load_ttl(ctx, load_ttl) {
            return Ok(lease);
        }

        let Some((ref coord, ref wakeup)) = self.config.scale_from_zero else {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Some(1),
                "no ready replicas",
            ));
        };

        if !self.pool.scale_from_zero() {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Some(1),
                "no ready replicas",
            ));
        }

        self.counters.held_requests.fetch_add(1, Ordering::AcqRel);
        self.counters.held_total.fetch_add(1, Ordering::Relaxed);
        let mut held = HeldRequestGuard {
            counter: &self.counters.held_requests,
            outcome: &self.counters.held_abandoned,
        };
        let head_bytes = estimate_request_head_bytes(req);

        match coord
            .acquire_or_hold_async(&self.pool, head_bytes, ctx, load_ttl, Some(wakeup))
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
            if stream.write_all(&hdr.encode()).await.is_err() {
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
            let Ok((mut sender, conn)) = builder.handshake(TokioIo::new(stream)).await else {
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
            let Ok((mut sender, conn)) = h1_client::handshake(TokioIo::new(stream)).await else {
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
            if stream.write_all(&hdr.encode()).await.is_err() {
                return build_error_response(
                    StatusCode::BAD_GATEWAY,
                    None,
                    "upstream websocket proxy v2 write failed",
                );
            }
        }

        let Ok((mut sender, conn)) = h1_client::handshake(TokioIo::new(stream)).await else {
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

// ===========================================================================
// 8. Domain Gate, Auth, RequestContext, Header Sanitization & Client-IP Helpers
// ===========================================================================

fn check_request_domain(
    hosts: &dyn IngressDirectory,
    config: &ServiceRouterConfig,
    req: &Request<Incoming>,
    meta: &ConnMeta,
) -> Result<ResolvedService, IngressResolveError> {
    if req.headers().get_all(header::HOST).iter().count() > 1 {
        return Err(IngressResolveError::NotFound);
    }
    let host_hdr = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(extract_host_without_port);
    let uri_host = req.uri().authority().map(|a| a.host());

    if let (Some(h), Some(u)) = (host_hdr, uri_host)
        && !h
            .trim_end_matches('.')
            .eq_ignore_ascii_case(u.trim_end_matches('.'))
    {
        return Err(IngressResolveError::NotFound);
    }

    let effective = host_hdr
        .or(uri_host)
        .or_else(|| {
            meta.authority
                .as_deref()
                .and_then(extract_host_without_port)
        })
        .ok_or(IngressResolveError::NotFound)?;

    // Only a valid DNS name of at most 253 bytes is worth a directory lookup.
    let host = normalize_dns_hostname(effective).map_err(|_| IngressResolveError::NotFound)?;
    resolve_service_host(hosts, &config.service_id, config.tenant_id, &host)
}

/// Resolve `host` and require it to be `service_id`'s, owned by `tenant_id`. A cache miss on
/// a directory that does I/O runs off the reactor via `block_in_place`.
fn resolve_service_host(
    hosts: &dyn IngressDirectory,
    service_id: &str,
    tenant_id: TenantId,
    host: &str,
) -> Result<ResolvedService, IngressResolveError> {
    let resolved = match hosts.resolve_hostname_cached(host) {
        Some(hit) => hit,
        None => match tokio::runtime::Handle::try_current() {
            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| hosts.resolve_hostname(host))
            }
            _ => hosts.resolve_hostname(host),
        },
    }?;
    if resolved.service_id != service_id || resolved.tenant_id != tenant_id {
        return Err(IngressResolveError::NotFound);
    }
    Ok(resolved)
}

/// Hosts the directory last said are this router's service; they refresh from their own budget.
const MAX_KNOWN_HOSTS: usize = 64;

/// The longest a request waits on another request's lookup for the same host.
const HOST_LOOKUP_WAIT: Duration = Duration::from_secs(1);

/// Initial per-host cooldown after a known host's directory lookup returns `Unavailable`.
const KNOWN_HOST_BACKOFF_BASE: Duration = Duration::from_millis(100);

/// Maximum per-host cooldown after repeated `Unavailable` lookups for a known host.
const KNOWN_HOST_BACKOFF_MAX: Duration = Duration::from_secs(5);

type Resolution = Result<ResolvedService, IngressResolveError>;

#[derive(Clone, Copy, Debug, Default)]
struct KnownHostState {
    consecutive_failures: u32,
    retry_after: Option<Instant>,
}

fn normalize_known_host(raw: &str) -> Option<String> {
    let host = extract_host_without_port(raw)?;
    normalize_dns_hostname(host).ok()
}

fn failure_backoff(base: Duration, max: Duration, consecutive_failures: u32) -> Duration {
    if base.is_zero() || max.is_zero() || consecutive_failures == 0 {
        return Duration::ZERO;
    }
    let shift = consecutive_failures.saturating_sub(1).min(31);
    base.saturating_mul(1u32 << shift).min(max)
}

enum LookupBudget<'a> {
    BackedOff,
    Budget(&'a TokenBucket),
}

struct TokenBucket {
    per_sec: f64,
    state: Mutex<(f64, Instant)>,
}

impl TokenBucket {
    fn new(per_sec: u32) -> Self {
        let per_sec = f64::from(per_sec);
        Self {
            per_sec,
            state: Mutex::new((per_sec, Instant::now())),
        }
    }

    fn refilled(&self) -> std::sync::MutexGuard<'_, (f64, Instant)> {
        let mut b = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let refill = now.saturating_duration_since(b.1).as_secs_f64() * self.per_sec;
        b.0 = (b.0 + refill).min(self.per_sec);
        b.1 = now;
        b
    }

    fn has_token(&self) -> bool {
        self.refilled().0 >= 1.0
    }

    fn take(&self) -> bool {
        let mut b = self.refilled();
        if b.0 >= 1.0 {
            b.0 -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Default)]
struct HostLookup {
    result: Mutex<Option<Resolution>>,
    done: Condvar,
}

/// The router's view of its host directory: cache hits pass straight through; a miss joins
/// the lookup already running for that host and shares its result, or starts one if the
/// budget allows. Hosts that resolved to this service (or were seeded at startup, at most
/// [`MAX_KNOWN_HOSTS`]) draw on their own budget, so junk hosts cannot starve them; any
/// rejecting answer drops them, and repeated `Unavailable` lookups back off per host so one
/// failing known host cannot exhaust `known_budget` for other known hosts.
struct GatedHosts {
    inner: Arc<dyn IngressDirectory>,
    service_id: String,
    tenant_id: TenantId,
    in_flight: Mutex<HashMap<String, Arc<HostLookup>>>,
    known: Mutex<HashMap<String, KnownHostState>>,
    known_budget: TokenBucket,
    other_budget: TokenBucket,
    wait: Duration,
    backoff_base: Duration,
    backoff_max: Duration,
}

impl GatedHosts {
    fn new(
        inner: Arc<dyn IngressDirectory>,
        per_sec: u32,
        service_id: String,
        tenant_id: TenantId,
        seeded_hosts: &[String],
    ) -> Self {
        let mut known = HashMap::new();
        for raw in seeded_hosts {
            if known.len() >= MAX_KNOWN_HOSTS {
                break;
            }
            if let Some(host) = normalize_known_host(raw) {
                known.entry(host).or_insert_with(KnownHostState::default);
            }
        }
        Self {
            inner,
            service_id,
            tenant_id,
            in_flight: Mutex::new(HashMap::new()),
            known: Mutex::new(known),
            known_budget: TokenBucket::new(per_sec),
            other_budget: TokenBucket::new(per_sec),
            wait: HOST_LOOKUP_WAIT,
            backoff_base: KNOWN_HOST_BACKOFF_BASE,
            backoff_max: KNOWN_HOST_BACKOFF_MAX,
        }
    }

    fn lookup_budget(&self, hostname: &str, now: Instant) -> LookupBudget<'_> {
        let known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        match known.get(hostname) {
            Some(state) => {
                if state.retry_after.is_some_and(|until| now < until) {
                    LookupBudget::BackedOff
                } else {
                    LookupBudget::Budget(&self.known_budget)
                }
            }
            None => LookupBudget::Budget(&self.other_budget),
        }
    }

    fn note(&self, hostname: &str, result: &Resolution, now: Instant) {
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        match result {
            Ok(r) if r.service_id == self.service_id && r.tenant_id == self.tenant_id => {
                if let Some(state) = known.get_mut(hostname) {
                    *state = KnownHostState::default();
                } else if known.len() < MAX_KNOWN_HOSTS {
                    known.insert(hostname.to_owned(), KnownHostState::default());
                }
            }
            Err(IngressResolveError::Unavailable) => {
                if let Some(state) = known.get_mut(hostname) {
                    state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                    let delay = failure_backoff(
                        self.backoff_base,
                        self.backoff_max,
                        state.consecutive_failures,
                    );
                    state.retry_after = (!delay.is_zero()).then(|| now + delay);
                }
            }
            _ => {
                known.remove(hostname);
            }
        }
    }
}

/// Publishes the leader's result to its waiters, `Unavailable` if it unwinds without one.
struct LookupLeader<'a> {
    gate: &'a GatedHosts,
    host: &'a str,
    lookup: Arc<HostLookup>,
}

impl LookupLeader<'_> {
    fn finish(&self, result: &Resolution) {
        *self.lookup.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(result.clone());
    }
}

impl Drop for LookupLeader<'_> {
    fn drop(&mut self) {
        self.gate
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(self.host);
        self.lookup
            .result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(Err(IngressResolveError::Unavailable));
        self.lookup.done.notify_all();
    }
}

impl IngressDirectory for GatedHosts {
    fn resolve_hostname(&self, hostname: &str) -> Resolution {
        let leader = {
            let mut in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(lookup) = in_flight.get(hostname).cloned() {
                drop(in_flight);
                let result = lookup.result.lock().unwrap_or_else(|e| e.into_inner());
                let (result, _) = lookup
                    .done
                    .wait_timeout_while(result, self.wait, |r| r.is_none())
                    .unwrap_or_else(|e| e.into_inner());
                return result
                    .clone()
                    .unwrap_or(Err(IngressResolveError::Unavailable));
            }
            if let Some(hit) = self.inner.resolve_hostname_cached(hostname) {
                return hit;
            }
            match self.lookup_budget(hostname, Instant::now()) {
                LookupBudget::BackedOff => return Err(IngressResolveError::Unavailable),
                LookupBudget::Budget(bucket) => {
                    if !bucket.take() {
                        return Err(IngressResolveError::Unavailable);
                    }
                }
            }
            let lookup = Arc::new(HostLookup::default());
            in_flight.insert(hostname.to_owned(), Arc::clone(&lookup));
            LookupLeader {
                gate: self,
                host: hostname,
                lookup,
            }
        };
        let result = self.inner.resolve_hostname(hostname);
        self.note(hostname, &result, Instant::now());
        leader.finish(&result);
        result
    }

    fn get_service_pool(&self, service_id: &str) -> Option<Arc<ServicePool>> {
        self.inner.get_service_pool(service_id)
    }

    /// A cache hit, a per-host failure backoff, or a refusal over budget needs no lookup.
    fn resolve_hostname_cached(&self, hostname: &str) -> Option<Resolution> {
        if let Some(hit) = self.inner.resolve_hostname_cached(hostname) {
            return Some(hit);
        }
        let in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if in_flight.contains_key(hostname) {
            return None;
        }
        let can_lookup = match self.lookup_budget(hostname, Instant::now()) {
            LookupBudget::BackedOff => false,
            LookupBudget::Budget(bucket) => bucket.has_token(),
        };
        (!can_lookup).then_some(Err(IngressResolveError::Unavailable))
    }
}

/// The credential of a single `Authorization: Bearer <token>` header (RFC 6750, scheme
/// case-insensitive). Repeated `Authorization` headers yield nothing.
fn bearer_credential(headers: &http::HeaderMap) -> Option<&[u8]> {
    let mut all = headers.get_all(header::AUTHORIZATION).iter();
    let raw = all.next()?;
    if all.next().is_some() {
        return None;
    }
    let bytes = raw.as_bytes();
    if bytes.len() <= 7 || !bytes[..6].eq_ignore_ascii_case(b"bearer") || bytes[6] != b' ' {
        return None;
    }
    let candidate = trim_ascii_whitespace(&bytes[7..]);
    (!candidate.is_empty()).then_some(candidate)
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn build_request_context(
    pool: &ServicePool,
    client_addr: SocketAddr,
    headers: &http::HeaderMap,
) -> RequestContext {
    let mut ctx = RequestContext::from_client_addr(client_addr);
    if let BalancingPolicy::BoundedConsistentHash { key_source, .. } = pool.policy() {
        match key_source {
            HashKeySource::ClientAddr => {}
            HashKeySource::Header(ref target_name) => {
                for val in headers.get_all(target_name.as_str()) {
                    if let Ok(s) = val.to_str() {
                        ctx.headers.push((target_name.clone(), s.to_owned()));
                    }
                }
            }
            HashKeySource::Cookie(_) => {
                for val in headers.get_all(header::COOKIE) {
                    if let Ok(s) = val.to_str() {
                        ctx.headers.push(("cookie".to_owned(), s.to_owned()));
                    }
                }
            }
        }
    }
    ctx
}

fn estimate_request_head_bytes(req: &Request<Incoming>) -> usize {
    let mut total = req.method().as_str().len() + req.uri().to_string().len() + 16;
    for (k, v) in req.headers() {
        total += k.as_str().len() + v.len() + 4;
    }
    total
}

fn is_websocket_upgrade(req: &Request<Incoming>) -> bool {
    if req.version() != Version::HTTP_11 {
        return false;
    }
    let has_ws_upgrade = req
        .headers()
        .get_all(header::UPGRADE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|s| {
            s.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("websocket"))
        });
    if !has_ws_upgrade {
        return false;
    }
    req.headers()
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|s| {
            s.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
        })
}

fn build_upstream_request(
    req: Request<Incoming>,
    meta: &ConnMeta,
    fwd_cfg: &ClientIpForwardingConfig,
    target_h2: bool,
    is_ws_upgrade: bool,
    replica_addr: SocketAddr,
) -> Request<Incoming> {
    let (mut parts, body) = req.into_parts();

    // Determine effective host / authority before rewriting headers.
    let host_from_header = parts
        .headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let host_from_uri = parts.uri.authority().map(|a| a.as_str().to_owned());
    let effective_host = host_from_header
        .or(host_from_uri)
        .or_else(|| meta.authority.clone());

    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");

    if target_h2 {
        parts.version = Version::HTTP_2;
        let auth_str = effective_host
            .clone()
            .unwrap_or_else(|| replica_addr.to_string());
        if let Ok(uri) = Uri::builder()
            .scheme("http")
            .authority(auth_str.as_str())
            .path_and_query(path_and_query)
            .build()
        {
            parts.uri = uri;
        }
        // RFC 9113 §8.2.2: strip HTTP/1.1 connection-specific headers when forwarding over HTTP/2.
        parts.headers.remove(header::CONNECTION);
        parts.headers.remove(header::UPGRADE);
        parts.headers.remove(header::TRANSFER_ENCODING);
        parts.headers.remove(HeaderName::from_static("keep-alive"));
        parts
            .headers
            .remove(HeaderName::from_static("proxy-connection"));
        // Remove Host because HTTP/2 carries :authority via URI (avoid mismatched duplicate).
        parts.headers.remove(header::HOST);
        // Preserve `te: trailers` for gRPC; drop any other TE values disallowed in HTTP/2.
        let keep_te_trailers = parts
            .headers
            .get_all(header::TE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|s| s.trim().eq_ignore_ascii_case("trailers"));
        parts.headers.remove(header::TE);
        if keep_te_trailers {
            parts
                .headers
                .insert(header::TE, HeaderValue::from_static("trailers"));
        }
    } else {
        parts.version = Version::HTTP_11;
        if let Ok(uri) = path_and_query.parse::<Uri>() {
            parts.uri = uri;
        }
        if !parts.headers.contains_key(header::HOST) {
            let host_str = effective_host
                .clone()
                .unwrap_or_else(|| replica_addr.to_string());
            if let Ok(hv) = HeaderValue::from_str(&host_str) {
                parts.headers.insert(header::HOST, hv);
            }
        }
        if !is_ws_upgrade {
            parts.headers.remove(header::CONNECTION);
            parts.headers.remove(HeaderName::from_static("keep-alive"));
            parts
                .headers
                .remove(HeaderName::from_static("proxy-connection"));
        }
    }

    // Reuse `proxy_tier::inject_client_ip_headers` for anti-spoofing XFF + RFC 7239 Forwarded!
    apply_client_ip_headers(
        &mut parts.headers,
        meta.client_addr.ip(),
        meta.proto,
        effective_host.as_deref(),
        fwd_cfg,
    );

    Request::from_parts(parts, body)
}

fn apply_client_ip_headers(
    headers: &mut http::HeaderMap,
    client_ip: IpAddr,
    proto: &str,
    host: Option<&str>,
    fwd_cfg: &ClientIpForwardingConfig,
) {
    let mut existing: Vec<(String, String)> = Vec::new();
    if fwd_cfg.trust_existing_xff {
        for v in headers.get_all("x-forwarded-for") {
            if let Ok(s) = v.to_str() {
                existing.push(("X-Forwarded-For".to_owned(), s.to_owned()));
            }
        }
        for v in headers.get_all(header::FORWARDED) {
            if let Ok(s) = v.to_str() {
                existing.push(("Forwarded".to_owned(), s.to_owned()));
            }
        }
    }
    headers.remove("x-forwarded-for");
    headers.remove(header::FORWARDED);

    let injected = inject_client_ip_headers(&existing, client_ip, proto, host, fwd_cfg);
    for (k, v) in injected {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(&v),
        ) {
            headers.insert(hn, hv);
        }
    }
}

fn strip_h1_hop_by_hop_response_headers(headers: &mut http::HeaderMap) {
    headers.remove(header::CONNECTION);
    headers.remove(header::TRANSFER_ENCODING);
    headers.remove(header::UPGRADE);
    headers.remove(HeaderName::from_static("keep-alive"));
    headers.remove(HeaderName::from_static("proxy-connection"));
}

fn build_401_response() -> Response<RouterBody> {
    let mut resp = Response::new(RouterBody::from_static(b"unauthorized"));
    *resp.status_mut() = StatusCode::UNAUTHORIZED;
    resp.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    resp
}

fn build_error_response(
    status: StatusCode,
    retry_after_secs: Option<u64>,
    body: &'static str,
) -> Response<RouterBody> {
    let mut resp = Response::new(RouterBody::from_static(body.as_bytes()));
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    if let Some(secs) = retry_after_secs
        && let Ok(hv) = HeaderValue::from_str(&secs.to_string())
    {
        resp.headers_mut().insert(header::RETRY_AFTER, hv);
    }
    resp
}

// ===========================================================================
// 9. Production `ServiceRouter` Lifecycle, Accept Loop & Graceful Draining
// ===========================================================================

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

        let worker_threads = config.worker_threads.max(1);
        let listen_bind = config.listen_addr;
        let connect_timeout = config.upstream_connect_timeout;
        let service_name = config.service_id.clone();

        let core = Arc::new(RouterCore {
            config,
            pool,
            upstream: Arc::new(UpstreamPool::new(connect_timeout)),
            active: Arc::new(ActiveRegistry::new()),
            counters: RouterCounters::new(),
        });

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
        let (p50, p99) = self.core.counters.queue_wait.percentiles_us();
        ServiceAutoscalerSignals {
            service_id: self.core.config.service_id.clone(),
            in_flight_requests: self.core.pool.total_in_flight(),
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
            ready_replicas: self.core.pool.eligible_replica_count(),
            draining_replicas: self.core.pool.draining_replica_count(),
            total_requests: self.core.counters.total_requests.load(Ordering::Acquire),
            rejected_auth: self.core.counters.rejected_auth.load(Ordering::Acquire),
            rejected_503: self.core.counters.rejected_503.load(Ordering::Acquire),
            queue_wait_p50_us: p50,
            queue_wait_p99_us: p99,
        }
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

        self.core.pool.mark_replica_draining(replica_id, deadline);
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

        self.core.pool.remove_replica(replica_id);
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

        self.core.pool.mark_replica_draining(replica_id, deadline);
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

        self.core.pool.remove_replica(replica_id);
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
    let mut shutdown_cmd: Option<ShutdownCommand> = None;

    loop {
        match race_biased(&mut shutdown_rx, listener.accept()).await {
            Either::Left(res) => {
                shutdown_cmd = res.ok();
                break;
            }
            Either::Right(Ok((stream, peer_addr))) => {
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
                    let _conn_guard = conn_guard;
                    serve_client_connection(stream, peer_addr, local_addr, tls_c, core_c, watcher)
                        .await;
                });
            }
            Either::Right(Err(_)) => break,
        }
    }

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
                    .max_concurrent_streams(1024)
                    .initial_connection_window_size(4 * 1024 * 1024)
                    .initial_stream_window_size(1024 * 1024);
                let conn = h2_builder.serve_connection(TokioIo::new(tls_stream), svc);
                let _ = watcher.watch(conn).await;
            } else {
                let mut auto = auto_server::Builder::new(TokioExecutor::new());
                auto.http2()
                    .max_concurrent_streams(1024)
                    .initial_connection_window_size(4 * 1024 * 1024)
                    .initial_stream_window_size(1024 * 1024);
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
            auto.http2()
                .max_concurrent_streams(1024)
                .initial_connection_window_size(4 * 1024 * 1024)
                .initial_stream_window_size(1024 * 1024);
            let conn = auto.serve_connection_with_upgrades(TokioIo::new(stream), svc);
            let _ = watcher.watch(conn).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_service_auth_constant_and_fail_closed_empty_tokens() {
        const { assert!(DEFAULT_SERVICE_AUTH_REQUIRED) };

        let default_with_tokens = ServiceAuthConfig::default_for_service(vec![b"tok-1".to_vec()]);
        assert_eq!(
            default_with_tokens.requires_auth(),
            DEFAULT_SERVICE_AUTH_REQUIRED
        );

        let default_empty = ServiceAuthConfig::default_for_service(Vec::new());
        assert_eq!(default_empty.requires_auth(), DEFAULT_SERVICE_AUTH_REQUIRED);

        // Fail-closed check: BearerTokens(vec![]) rejects every request (missing or present header).
        let mut no_hdr = http::HeaderMap::new();
        assert!(!ServiceAuthConfig::BearerTokens(vec![]).allows(&no_hdr));
        no_hdr.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer anything"),
        );
        assert!(!ServiceAuthConfig::BearerTokens(vec![]).allows(&no_hdr));

        // Explicit per-service overrides work independently of DEFAULT_SERVICE_AUTH_REQUIRED.
        let forced_public = ServiceAuthConfig::for_service(Some(false), vec![b"tok-1".to_vec()]);
        assert!(!forced_public.requires_auth());
        assert!(forced_public.allows(&http::HeaderMap::new()));

        let forced_auth = ServiceAuthConfig::for_service(Some(true), vec![b"tok-1".to_vec()]);
        assert!(forced_auth.requires_auth());
        assert!(!forced_auth.allows(&http::HeaderMap::new()));
        let mut valid_hdr = http::HeaderMap::new();
        valid_hdr.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer tok-1"),
        );
        assert!(forced_auth.allows(&valid_hdr));

        // ServiceRouterConfig builder hooks cleanly.
        let cfg =
            ServiceRouterConfig::default().with_default_service_auth(vec![b"s3cr3t".to_vec()]);
        assert_eq!(cfg.auth.requires_auth(), DEFAULT_SERVICE_AUTH_REQUIRED);
    }

    const TOKEN: &[u8] = b"rvst_0123456789abcdef01234567.c0ffee";

    fn hashed(token_id: &str, token: &[u8], salt: [u8; 16]) -> HashedServiceToken {
        HashedServiceToken {
            token_id: token_id.to_owned(),
            salt,
            hash: service_token_hash(&salt, token),
        }
    }

    fn snapshot(auth_required: bool, tokens: Vec<HashedServiceToken>) -> ServiceAuthSnapshot {
        ServiceAuthSnapshot {
            auth_required,
            tokens,
            fetched_at: Instant::now(),
            max_age: Duration::from_secs(5),
        }
    }

    fn bearer(value: &str) -> http::HeaderMap {
        let mut h = http::HeaderMap::new();
        h.insert(header::AUTHORIZATION, HeaderValue::from_str(value).unwrap());
        h
    }

    #[test]
    fn service_token_hash_matches_issue_278_definition() {
        let salt = [7u8; 16];
        let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
        ctx.update(b"rvisor-service-token-v1\0");
        ctx.update(&salt);
        ctx.update(TOKEN);
        assert_eq!(
            service_token_hash(&salt, TOKEN).as_slice(),
            ctx.finish().as_ref()
        );
    }

    #[test]
    fn hashed_tokens_accept_only_the_right_bearer_token() {
        let auth = Arc::new(HashedServiceAuth::new());
        let cfg = ServiceAuthConfig::HashedTokens(Arc::clone(&auth));
        assert!(!cfg.allows(&bearer("Bearer rvst_0123456789abcdef01234567.c0ffee")));

        auth.install(snapshot(
            true,
            vec![hashed("0123456789abcdef01234567", TOKEN, [9; 16])],
        ));
        assert!(cfg.allows(&bearer("Bearer rvst_0123456789abcdef01234567.c0ffee")));
        assert!(cfg.allows(&bearer("bearer  rvst_0123456789abcdef01234567.c0ffee ")));

        // Wrong secret, unknown id, malformed, wrong scheme, missing.
        assert!(!cfg.allows(&bearer("Bearer rvst_0123456789abcdef01234567.c0ffef")));
        assert!(!cfg.allows(&bearer("Bearer rvst_ffffffffffffffffffffffff.c0ffee")));
        assert!(!cfg.allows(&bearer("Bearer rvst_0123456789abcdef01234567.")));
        assert!(!cfg.allows(&bearer("Bearer rvst_.c0ffee")));
        assert!(!cfg.allows(&bearer("Bearer 0123456789abcdef01234567.c0ffee")));
        assert!(!cfg.allows(&bearer("Basic rvst_0123456789abcdef01234567.c0ffee")));
        assert!(!cfg.allows(&http::HeaderMap::new()));

        // Never from anywhere but `Authorization`: a query-string or other-header token is not read.
        let mut elsewhere = http::HeaderMap::new();
        elsewhere.insert(
            HeaderName::from_static("x-rvisor-token"),
            HeaderValue::from_static("rvst_0123456789abcdef01234567.c0ffee"),
        );
        assert!(!cfg.allows(&elsewhere));

        // Two `Authorization` headers are ambiguous: refused even if one is right.
        let mut twice = bearer("Bearer rvst_0123456789abcdef01234567.c0ffee");
        twice.append(header::AUTHORIZATION, HeaderValue::from_static("Bearer x"));
        assert!(!cfg.allows(&twice));

        // Revocation: the next snapshot without the token refuses it.
        auth.install(snapshot(true, Vec::new()));
        assert!(!cfg.allows(&bearer("Bearer rvst_0123456789abcdef01234567.c0ffee")));

        // `auth_required: false` from the API admits anyone; clearing denies again.
        auth.install(snapshot(false, Vec::new()));
        assert!(cfg.allows(&http::HeaderMap::new()));
        auth.clear();
        assert!(!cfg.allows(&http::HeaderMap::new()));
    }

    #[test]
    fn hashed_tokens_deny_everything_once_the_snapshot_is_older_than_max_age() {
        let auth = HashedServiceAuth::new();
        let fetched_at = Instant::now();
        let max_age = Duration::from_millis(5000);
        let good = Some(TOKEN);
        auth.install(ServiceAuthSnapshot {
            auth_required: true,
            tokens: vec![hashed("0123456789abcdef01234567", TOKEN, [1; 16])],
            fetched_at,
            max_age,
        });
        assert!(auth.allows(good, fetched_at + max_age - Duration::from_millis(1)));
        assert!(!auth.allows(good, fetched_at + max_age));

        auth.install(ServiceAuthSnapshot {
            auth_required: false,
            tokens: Vec::new(),
            fetched_at,
            max_age,
        });
        assert!(auth.allows(None, fetched_at));
        assert!(!auth.allows(None, fetched_at + max_age));
    }

    #[test]
    fn remote_sign_scheme_detects_p384_and_maps_to_rustls() {
        // SubjectPublicKeyInfo algorithm of a P-384 key: id-ecPublicKey + secp384r1.
        let p384_spki_alg = [
            0x30, 0x10, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x05, 0x2b,
            0x81, 0x04, 0x00, 0x22,
        ];
        assert_eq!(
            detect_remote_sign_scheme(&p384_spki_alg),
            RemoteSignScheme::EcdsaP384Sha384
        );
        assert_eq!(
            RemoteSignScheme::EcdsaP384Sha384.as_wire_str(),
            "ecdsa_p384_sha384"
        );
        assert_eq!(
            rustls_sign_scheme(RemoteSignScheme::EcdsaP384Sha384),
            SignatureScheme::ECDSA_NISTP384_SHA384
        );
    }

    /// Every lookup blocks until released, then answers `answer`; caches nothing.
    struct BlockingDir {
        lookups: AtomicUsize,
        released: Mutex<bool>,
        release: Condvar,
        answer: Resolution,
    }

    impl BlockingDir {
        fn new(answer: Resolution) -> Arc<Self> {
            Arc::new(Self {
                lookups: AtomicUsize::new(0),
                released: Mutex::new(false),
                release: Condvar::new(),
                answer,
            })
        }

        fn open(&self) {
            *self.released.lock().unwrap() = true;
            self.release.notify_all();
        }
    }

    impl IngressDirectory for BlockingDir {
        fn resolve_hostname(&self, _hostname: &str) -> Resolution {
            self.lookups.fetch_add(1, Ordering::AcqRel);
            let released = self.released.lock().unwrap();
            drop(self.release.wait_while(released, |r| !*r).unwrap());
            self.answer.clone()
        }

        fn get_service_pool(&self, _service_id: &str) -> Option<Arc<ServicePool>> {
            None
        }

        fn resolve_hostname_cached(&self, _hostname: &str) -> Option<Resolution> {
            None
        }
    }

    fn resolved(service_id: &str) -> Resolution {
        Ok(ResolvedService {
            service_id: service_id.into(),
            tenant_id: 10,
            network_id: 1,
            exposure: crate::proxy_tier::ExposureMode::SharedProxy,
            matched_hostname: String::new(),
            is_custom_domain: false,
            cert_id: None,
            pool: Arc::new(ServicePool::new(
                service_id.into(),
                10,
                1,
                BalancingPolicy::LeastInFlight,
                false,
            )),
        })
    }

    fn gated(dir: &Arc<BlockingDir>, per_sec: u32) -> Arc<GatedHosts> {
        let inner: Arc<dyn IngressDirectory> = dir.clone();
        Arc::new(GatedHosts::new(inner, per_sec, "web".into(), 10, &[]))
    }

    fn joined(gate: &GatedHosts, host: &str) -> usize {
        gate.in_flight
            .lock()
            .unwrap()
            .get(host)
            .map_or(0, Arc::strong_count)
    }

    fn wait_for(what: &str, mut pred: impl FnMut() -> bool) {
        let start = Instant::now();
        while !pred() {
            assert!(start.elapsed() < Duration::from_secs(30), "{what}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn waiters_share_the_leaders_failed_lookup() {
        let dir = BlockingDir::new(Err(IngressResolveError::Unavailable));
        let gate = gated(&dir, 1000);
        let clients: Vec<_> = (0..8)
            .map(|_| {
                let gate = Arc::clone(&gate);
                thread::spawn(move || gate.resolve_hostname("same.example"))
            })
            .collect();
        // The map's entry, the leader's and seven waiters'.
        wait_for("all eight requests join one lookup", || {
            joined(&gate, "same.example") == 9
        });
        dir.open();
        for c in clients {
            assert_eq!(
                c.join().unwrap().err(),
                Some(IngressResolveError::Unavailable)
            );
        }
        assert_eq!(dir.lookups.load(Ordering::Acquire), 1);
        assert_eq!(joined(&gate, "same.example"), 0);
    }

    #[test]
    fn waiting_on_another_requests_lookup_is_bounded() {
        let dir = BlockingDir::new(resolved("web"));
        let mut g = GatedHosts::new(dir.clone(), 1000, "web".into(), 10, &[]);
        g.wait = Duration::from_millis(100);
        let gate = Arc::new(g);
        let leader = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || gate.resolve_hostname("slow.example").is_ok())
        };
        wait_for("the leader's lookup starts", || {
            joined(&gate, "slow.example") > 0
        });
        let (tx, rx) = mpsc::channel();
        let waiter = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || tx.send(gate.resolve_hostname("slow.example").err()))
        };
        let got = rx.recv_timeout(Duration::from_secs(30));
        dir.open();
        assert_eq!(
            got.expect("the waiter must give up"),
            Some(IngressResolveError::Unavailable)
        );
        waiter.join().unwrap().unwrap();
        assert!(leader.join().unwrap());
        assert_eq!(dir.lookups.load(Ordering::Acquire), 1);
    }

    #[test]
    fn only_this_services_hosts_become_known_and_they_are_bounded() {
        let ours = BlockingDir::new(resolved("web"));
        ours.open();
        let gate = gated(&ours, 1000);
        for i in 0..MAX_KNOWN_HOSTS + 10 {
            assert!(gate.resolve_hostname(&format!("h{i}.example")).is_ok());
        }
        assert_eq!(gate.known.lock().unwrap().len(), MAX_KNOWN_HOSTS);

        for answer in [
            resolved("other"),
            Err(IngressResolveError::NotFound),
            Err(IngressResolveError::CustomDomainRevoked),
        ] {
            let dir = BlockingDir::new(answer);
            dir.open();
            let gate = gated(&dir, 1000);
            gate.known
                .lock()
                .unwrap()
                .insert("h.example".into(), KnownHostState::default());
            gate.resolve_hostname("h.example").ok();
            assert!(gate.known.lock().unwrap().is_empty());
        }

        let down = BlockingDir::new(Err(IngressResolveError::Unavailable));
        down.open();
        let gate = gated(&down, 1000);
        gate.known
            .lock()
            .unwrap()
            .insert("h.example".into(), KnownHostState::default());
        gate.resolve_hostname("h.example").ok();
        assert!(
            gate.known.lock().unwrap().contains_key("h.example"),
            "a failed lookup keeps the host known"
        );
    }

    #[test]
    fn over_budget_refusal_is_answered_without_a_lookup() {
        let dir = BlockingDir::new(Err(IngressResolveError::NotFound));
        dir.open();
        let gate = gated(&dir, 3);
        gate.known
            .lock()
            .unwrap()
            .insert("ours.example".into(), KnownHostState::default());
        while gate.other_budget.take() {}
        assert_eq!(
            gate.resolve_hostname_cached("junk.example")
                .map(|r| r.err()),
            Some(Some(IngressResolveError::Unavailable))
        );
        assert!(gate.resolve_hostname_cached("ours.example").is_none());
        assert_eq!(dir.lookups.load(Ordering::Acquire), 0);
    }

    #[test]
    fn seeded_known_hosts_are_normalized_deduplicated_and_capped() {
        let dir = BlockingDir::new(resolved("web"));
        dir.open();
        let mut seeds = vec![
            "  App.Example.COM.:443  ".to_owned(),
            "app.example.com".to_owned(),
            "APP.EXAMPLE.COM.".to_owned(),
            "".to_owned(),
            "   ".to_owned(),
            "singlelabel".to_owned(),
            "[::1]:443".to_owned(),
            "bad host.example".to_owned(),
        ];
        for i in 0..MAX_KNOWN_HOSTS + 20 {
            seeds.push(format!("H{i}.Example.COM."));
        }
        let gate = GatedHosts::new(dir, 100, "web".into(), 10, &seeds);
        let known = gate.known.lock().unwrap();
        assert_eq!(known.len(), MAX_KNOWN_HOSTS);
        assert!(known.contains_key("app.example.com"));
        assert!(known.contains_key("h0.example.com"));
        assert!(known.contains_key(&format!("h{}.example.com", MAX_KNOWN_HOSTS - 2)));
        assert!(!known.contains_key(&format!("h{}.example.com", MAX_KNOWN_HOSTS - 1)));
    }

    /// Per-host programmable directory with per-host lookup counts and no caching.
    struct PerHostDir {
        answers: Mutex<HashMap<String, Resolution>>,
        lookups: Mutex<HashMap<String, usize>>,
    }

    impl PerHostDir {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                answers: Mutex::new(HashMap::new()),
                lookups: Mutex::new(HashMap::new()),
            })
        }

        fn set(&self, host: &str, answer: Resolution) {
            self.answers.lock().unwrap().insert(host.to_owned(), answer);
        }

        fn lookups_for(&self, host: &str) -> usize {
            self.lookups.lock().unwrap().get(host).copied().unwrap_or(0)
        }
    }

    impl IngressDirectory for PerHostDir {
        fn resolve_hostname(&self, hostname: &str) -> Resolution {
            *self
                .lookups
                .lock()
                .unwrap()
                .entry(hostname.to_owned())
                .or_insert(0) += 1;
            self.answers
                .lock()
                .unwrap()
                .get(hostname)
                .cloned()
                .unwrap_or(Err(IngressResolveError::NotFound))
        }

        fn get_service_pool(&self, _service_id: &str) -> Option<Arc<ServicePool>> {
            None
        }

        fn resolve_hostname_cached(&self, _hostname: &str) -> Option<Resolution> {
            None
        }
    }

    #[test]
    fn failing_known_host_backs_off_without_starving_peer_and_recovers() {
        assert_eq!(
            failure_backoff(Duration::from_millis(50), Duration::from_millis(200), 1),
            Duration::from_millis(50)
        );
        assert_eq!(
            failure_backoff(Duration::from_millis(50), Duration::from_millis(200), 2),
            Duration::from_millis(100)
        );
        assert_eq!(
            failure_backoff(Duration::from_millis(50), Duration::from_millis(200), 3),
            Duration::from_millis(200)
        );
        assert_eq!(
            failure_backoff(Duration::from_millis(50), Duration::from_millis(200), 32),
            Duration::from_millis(200)
        );

        let dir = PerHostDir::new();
        dir.set("failing.example", Err(IngressResolveError::Unavailable));
        dir.set("healthy.example", resolved("web"));

        let seeds = vec!["failing.example".to_owned(), "healthy.example".to_owned()];
        let mut gate = GatedHosts::new(dir.clone(), 2, "web".into(), 10, &seeds);
        gate.backoff_base = Duration::from_millis(40);
        gate.backoff_max = Duration::from_millis(160);

        // Hammer the failing known host: only the first request consumes a token and hits
        // `inner`; subsequent requests during cooldown are refused immediately.
        for _ in 0..20 {
            assert_eq!(
                gate.resolve_hostname("failing.example").err(),
                Some(IngressResolveError::Unavailable)
            );
        }
        assert_eq!(dir.lookups_for("failing.example"), 1);
        assert_eq!(
            gate.resolve_hostname_cached("failing.example")
                .map(|r| r.err()),
            Some(Some(IngressResolveError::Unavailable))
        );

        // The peer known host is not starved out of `known_budget`.
        assert!(gate.resolve_hostname("healthy.example").is_ok());
        assert_eq!(dir.lookups_for("healthy.example"), 1);

        // Once the directory recovers and cooldown elapses, the failing host recovers and
        // resets its backoff state.
        dir.set("failing.example", resolved("web"));
        wait_for("failing known host recovers after backoff", || {
            gate.resolve_hostname("failing.example").is_ok()
        });
        let state = gate.known.lock().unwrap()["failing.example"];
        assert_eq!(state.consecutive_failures, 0);
        assert!(state.retry_after.is_none());
    }
}
