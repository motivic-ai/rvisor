use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rvisor_protocol::ProjectId;

use crate::api_client::AsyncRemoteSignerPool;
use crate::proxy_tier::{
    ClientIpForwardingConfig, IngressDirectory, ReplicaWakeup, ScaleFromZeroCoordinator,
};

use super::auth::ServiceAuthConfig;
use super::variant::{VariantRoutingConfig, VariantRoutingSource};

/// Boxed error type returned by streaming HTTP bodies.
pub type RouterError = Box<dyn std::error::Error + Send + Sync>;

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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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

/// Strictly declarative configuration for a per-service tenant-boundary [`super::ServiceRouter`].
#[derive(Clone)]
pub struct ServiceRouterConfig {
    pub service_id: String,
    pub tenant_id: ProjectId,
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
    /// Optional declarative multi-variant pool routing (`ServerTemplate.pool(...)`, Issue #2900).
    /// When `None`, all requests route directly to the router's primary `ServicePool`.
    pub variant_routing: Option<VariantRoutingConfig>,
    /// Optional live source of per-service [`VariantRoutingConfig`] (for example
    /// [`crate::api_client::ApiIngressDirectory`]). Synchronized at startup and whenever the
    /// source's monotonic generation changes, with a lock-free fast path on steady-state requests.
    pub variant_source: Option<Arc<dyn VariantRoutingSource>>,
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

    /// Configure declarative multi-variant pool routing (header and/or path-prefix rules).
    pub fn with_variant_routing(mut self, cfg: VariantRoutingConfig) -> Self {
        self.variant_routing = Some(cfg);
        self
    }

    /// Attach a live [`VariantRoutingSource`] for automatic variant routing hot-reload.
    pub fn with_variant_source(mut self, source: Arc<dyn VariantRoutingSource>) -> Self {
        self.variant_source = Some(source);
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
            variant_routing: None,
            variant_source: None,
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
            .field("variant_routing", &self.variant_routing)
            .field("variant_source_enabled", &self.variant_source.is_some())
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
