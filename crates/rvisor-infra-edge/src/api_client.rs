//! HTTP/1.1 client for `rvisor-infra-edge` <-> `rvisor-infra-api` ingress integration (Issue #105).
//!
//! Pure-Rust, `#![forbid(unsafe_code)]`, zero external workspace dependencies.
//!
//! Provides:
//! 1. [`ApiIngressDirectory`]: TTL-cached [`IngressDirectory`] + [`AcmeChallengeLookup`] client
//!    for `GET /v1/ingress/lookup?host=<sni>`, `GET /v1/ingress/acme/{host}/{token}`, and
//!    `GET /v1/internal/aliases?network_id=<u64>&alias=<name>`, with monotonic `directory_version`
//!    tracking, negative fail-closed caching, and in-place live [`ServicePool`] reconciliation
//!    that preserves active [`crate::proxy_tier::InFlightLease`] counters.
//! 2. [`DirectoryVersionWatcher`] & [`ApiReplicaWakeup`]: non-blocking [`ReplicaWakeup`] client
//!    posting `POST /v1/internal/ingress/wakeup` (`"wait": false`) and a single per-process
//!    long-poller on `GET /v1/internal/ingress/version` that invalidates and refreshes the paired
//!    [`ApiIngressDirectory`] when the directory version rises.
//! 3. [`AsyncRemoteSignerPool`] & [`HttpRemoteSignBackend`]: dedicated bounded worker-thread
//!    remote signing pool enforcing RFC 8446 §4.4.3 98-byte server `CertificateVerify` prefix
//!    validation before queueing, per-tenant token-bucket rate limiting (Hazard B:F4.3),
//!    non-blocking reactor submission (`SignTicket::try_recv` / `recv_timeout`), and clean RAII
//!    shutdown — fixing the `-35%` single-thread sync-sign reactor stall measured in Issue #101.
//! 4. [`HttpCertFetchClient`]: internal certificate fetch client for
//!    `POST /v1/internal/ingress/certs/fetch` with private key material redacted in [`fmt::Debug`].

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::{self, Write as _};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{JobId, TenantId};

use crate::blackout::{DEFAULT_DATA_PREFIX_48, derive_sandbox_ipv6};
use crate::proxy_tier::{
    AcmeChallengeLookup, BalancingPolicy, ExposureMode, HashKeySource, IngressDirectory,
    IngressResolveError, ReplicaHealth, ReplicaWakeup, ResolvedService, ScaleFromZeroCoordinator,
    ServicePool, WakeDemand, WakeupError, is_valid_acme_token, normalize_hostname,
};
use crate::router::SandboxLocation;
use crate::service_router::{
    HashedServiceAuth, HashedServiceToken, ServiceAuthConfig, ServiceAuthSnapshot,
};
use crate::svid_mtls::{DEFAULT_INTERNAL_SNI, SvidMtlsClient};

/// Maximum HTTP response header section size accepted from the API server (64 KiB).
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;

/// Maximum HTTP response body size accepted from the API server (4 MiB).
const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;

// ===========================================================================
// 1. Client Configuration & Error Types
// ===========================================================================

/// Configuration for talking to `rvisor-infra-api` over HTTP/1.1.
///
/// Secrets (`bearer_token`, `signer_token`) are redacted in [`fmt::Debug`].
#[derive(Clone)]
pub struct ApiClientConfig {
    pub base_addr: SocketAddr,
    pub bearer_token: Option<String>,
    pub signer_token: Option<String>,
    pub connect_timeout: Duration,
    pub io_timeout: Duration,
    /// Optional per-connection mTLS 1.3 X.509-SVID client configuration (`rvisor-infra-svid`).
    ///
    /// When `None`, connects over plaintext TCP (backward-compatible default).
    pub svid_mtls: Option<SvidMtlsClient>,
}

impl ApiClientConfig {
    /// Construct a default configuration pointing at `base_addr`.
    pub fn new(base_addr: SocketAddr) -> Self {
        Self {
            base_addr,
            bearer_token: None,
            signer_token: None,
            connect_timeout: Duration::from_secs(2),
            io_timeout: Duration::from_secs(5),
            svid_mtls: None,
        }
    }

    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }

    pub fn with_signer_token(mut self, token: impl Into<String>) -> Self {
        self.signer_token = Some(token.into());
        self
    }

    /// Alias for [`Self::with_signer_token`] matching `rvisor-infra-api`'s `--ingress-signer-token`.
    pub fn with_ingress_signer_token(self, token: impl Into<String>) -> Self {
        self.with_signer_token(token)
    }

    pub fn with_timeouts(mut self, connect_timeout: Duration, io_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self.io_timeout = io_timeout;
        self
    }

    /// Enable per-connection mTLS 1.3 X.509-SVID authentication for requests to `rvisor-infra-api`.
    pub fn with_svid_mtls(mut self, client: SvidMtlsClient) -> Self {
        self.svid_mtls = Some(client);
        self
    }

    /// Enable per-connection mTLS 1.3 X.509-SVID authentication using a pre-built
    /// `rustls::ClientConfig` (for example from `rvisor_infra_svid::build_mtls_client_config`).
    pub fn with_svid_client_config(mut self, client_config: Arc<rustls::ClientConfig>) -> Self {
        self.svid_mtls = Some(SvidMtlsClient::from_config(
            client_config,
            DEFAULT_INTERNAL_SNI,
        ));
        self
    }
}

impl fmt::Debug for ApiClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiClientConfig")
            .field("base_addr", &self.base_addr)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "signer_token",
                &self.signer_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("connect_timeout", &self.connect_timeout)
            .field("io_timeout", &self.io_timeout)
            .field("svid_mtls", &self.svid_mtls.is_some())
            .finish()
    }
}

/// Errors returned by HTTP API client operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ApiClientError {
    /// Local input failed validation (e.g., invalid hostname, token, or header injection).
    InvalidInput(String),
    /// TCP connection, timeout, or socket I/O error.
    Io(String),
    /// Server returned a malformed HTTP, JSON, or base64 payload.
    InvalidResponse(String),
    /// Server returned a non-success HTTP status code (carrying parsed `error`,
    /// `directory_epoch`, and `directory_version` when present in the JSON body).
    ApiError {
        status: u16,
        code: String,
        directory_epoch: Option<u64>,
        directory_version: Option<u64>,
    },
}

impl fmt::Display for ApiClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid api client input: {msg}"),
            Self::Io(msg) => write!(f, "api client io error: {msg}"),
            Self::InvalidResponse(msg) => write!(f, "invalid api response: {msg}"),
            Self::ApiError {
                status,
                code,
                directory_epoch,
                directory_version,
            } => {
                write!(f, "api error status={status} code={code}")?;
                if let Some(epoch) = directory_epoch {
                    write!(f, " directory_epoch={epoch:016x}")?;
                }
                if let Some(ver) = directory_version {
                    write!(f, " directory_version={ver}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ApiClientError {}

// ===========================================================================
// 2. Wire Contract Types (`rvisor-infra-api` routes_m5.rs)
// ===========================================================================

/// Domain classification returned by `GET /v1/ingress/lookup`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ApiDomainKind {
    PlatformWildcard,
    Custom,
}

/// Ownership state returned by `GET /v1/ingress/lookup`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ApiOwnershipState {
    PlatformWildcard,
    Verified,
    PendingOwnership,
    Revoked,
}

/// TLS handling mode for a single-job ingress target.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ApiTlsMode {
    Terminate,
    Passthrough,
}

/// Replica health/drain state returned inside a `replica_pool` lookup target.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ApiReplicaState {
    Healthy,
    Draining,
    Unhealthy,
}

/// One replica descriptor inside [`ApiReplicaPoolTarget`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiReplicaEntry {
    pub job_id: JobId,
    pub endpoint: SocketAddr,
    pub state: ApiReplicaState,
    pub reported_load_score: Option<u32>,
}

/// Target payload when `"target": { "kind": "single_job", ... }`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiSingleJobTarget {
    pub job_id: JobId,
    pub port: u16,
    pub tls_mode: ApiTlsMode,
    /// Optional direct backend `SocketAddr` when supplied by the API or test fixture.
    pub endpoint: Option<SocketAddr>,
}

/// Target payload when `"target": { "kind": "replica_pool", ... }`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiReplicaPoolTarget {
    pub service_id: String,
    pub tenant_id: TenantId,
    pub balancing_policy: BalancingPolicy,
    pub scale_from_zero: bool,
    pub drain_timeout_ms: u64,
    pub hold_timeout_ms: Option<u64>,
    pub max_held: Option<u32>,
    pub replicas: Vec<ApiReplicaEntry>,
}

/// Target variant returned by `GET /v1/ingress/lookup`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ApiIngressTarget {
    SingleJob(ApiSingleJobTarget),
    ReplicaPool(ApiReplicaPoolTarget),
}

impl ApiIngressTarget {
    fn service_id(&self) -> Cow<'_, str> {
        match self {
            Self::ReplicaPool(target) => Cow::Borrowed(&target.service_id),
            Self::SingleJob(target) => Cow::Owned(format!("job:{}", target.job_id)),
        }
    }
}

/// Parsed `200 OK` response from `GET /v1/ingress/lookup?host=<normalized_sni>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiIngressLookup {
    pub routable: bool,
    pub hostname: String,
    pub directory_epoch: u64,
    pub directory_version: u64,
    pub tenant_id: TenantId,
    pub domain_kind: ApiDomainKind,
    pub exposure_mode: ExposureMode,
    pub cert_id: Option<u64>,
    pub cert_tenant_id: Option<TenantId>,
    pub ownership_state: ApiOwnershipState,
    pub target: ApiIngressTarget,
}

// ===========================================================================
// 3. `ApiIngressDirectory`: TTL-Cached Ingress Directory + ACME + Aliases
// ===========================================================================

/// Configuration for [`ApiIngressDirectory`].
#[derive(Clone, Debug)]
pub struct ApiIngressDirectoryConfig {
    pub client: ApiClientConfig,
    /// TTL for positive lookup cache entries (default: 5 seconds).
    pub positive_ttl: Duration,
    /// TTL for negative / fail-closed (`400`/`403`/`404`) cache entries (default: 2 seconds).
    pub negative_ttl: Duration,
    /// Fallback `max_staleness_ms` for `LeastLoadedReported` when omitted on the wire (default: 30s).
    pub default_reported_load_max_staleness_ms: u64,
    /// Fallback `drain_timeout_ms` when omitted on the wire (default: 30s).
    pub default_drain_timeout_ms: u64,
    /// `/48` IPv6 data-plane prefix used to derive a sandbox member's address from its `job_id`
    /// when a `replica_pool` lookup member carries `"port"` instead of `"endpoint"` (default:
    /// [`DEFAULT_DATA_PREFIX_48`], `fd00:7276:0000::/48`).
    ///
    /// The L7 proxy connects to the derived `[<sandbox address>]:<port>` with plain kernel
    /// `TcpStream::connect`. The edge host must route this prefix into the edge's TUN device
    /// with the edge-ingress address as source:
    /// `ip -6 route add fd00:7276::/48 dev <tun> src <edge-ingress-addr>`.
    pub data_prefix_48: [u8; 6],
}

impl ApiIngressDirectoryConfig {
    pub fn new(client: ApiClientConfig) -> Self {
        Self {
            client,
            positive_ttl: Duration::from_secs(5),
            negative_ttl: Duration::from_secs(2),
            default_reported_load_max_staleness_ms: 30_000,
            default_drain_timeout_ms: 30_000,
            data_prefix_48: DEFAULT_DATA_PREFIX_48,
        }
    }

    pub fn with_ttls(mut self, positive_ttl: Duration, negative_ttl: Duration) -> Self {
        self.positive_ttl = positive_ttl;
        self.negative_ttl = negative_ttl;
        self
    }

    /// Override the `/48` IPv6 prefix used to derive addresses for `{"job_id", "port"}` members.
    pub fn with_data_prefix_48(mut self, data_prefix_48: [u8; 6]) -> Self {
        self.data_prefix_48 = data_prefix_48;
        self
    }

    /// Enable per-connection mTLS 1.3 X.509-SVID authentication for API directory queries.
    pub fn with_svid_mtls(mut self, client: SvidMtlsClient) -> Self {
        self.client = self.client.with_svid_mtls(client);
        self
    }
}

/// Above this many cached hostnames, expired entries are swept on insert, and a new negative
/// entry is dropped rather than stored if the sweep frees nothing.
pub const MAX_CACHED_HOSTS: usize = 4096;

enum CachedLookupEntry {
    Positive {
        resolved: ResolvedService,
        raw: Box<ApiIngressLookup>,
        directory_version: u64,
        expires_at: Instant,
    },
    Negative {
        error: IngressResolveError,
        directory_version: Option<u64>,
        expires_at: Instant,
    },
}

impl CachedLookupEntry {
    fn expires_at(&self) -> Instant {
        match self {
            Self::Positive { expires_at, .. } | Self::Negative { expires_at, .. } => *expires_at,
        }
    }

    fn directory_version(&self) -> Option<u64> {
        match self {
            Self::Positive {
                directory_version, ..
            } => Some(*directory_version),
            Self::Negative {
                directory_version, ..
            } => *directory_version,
        }
    }
}

/// Make room for `key`: sweep expired entries once the map is at [`MAX_CACHED_HOSTS`].
/// Returns `false` if it is still full and `key` is new.
fn make_room(by_host: &mut HashMap<String, CachedLookupEntry>, key: &str, now: Instant) -> bool {
    if by_host.len() < MAX_CACHED_HOSTS || by_host.contains_key(key) {
        return true;
    }
    by_host.retain(|_, e| e.expires_at() > now);
    by_host.len() < MAX_CACHED_HOSTS
}

struct DirectoryCacheState {
    by_host: HashMap<String, CachedLookupEntry>,
    /// Persistent live pools keyed by `service_id` so refreshes reconcile in-place
    /// without resetting active `InFlightLease` counters.
    pools_by_service: HashMap<String, Arc<ServicePool>>,
    /// Keys of `pools_by_service` whose pool is a `SingleJob` route's, not a replica pool's.
    single_job_services: HashSet<String>,
    /// Highest `directory_version` applied to each service's live pool (`ReplicaPool` keyed by
    /// `service_id`, `SingleJob` keyed by `job:<job_id>`). Cleared when `directory_epoch`
    /// changes.
    applied_version_by_service: HashMap<String, u64>,
    /// Reverse index `service_id -> known normalized hostnames` for targeted invalidation.
    hostnames_by_service: HashMap<String, HashSet<String>>,
    /// Current `directory_epoch` observed from `rvisor-infra-api` (`None` before any stamped
    /// answer has been observed).
    directory_epoch: Option<u64>,
    /// Highest observed `directory_version` within `directory_epoch` across lookup, error, ACME,
    /// alias, wakeup, and version-poll calls.
    directory_version: u64,
    /// Number of `directory_epoch` changes observed after the initial epoch was learned.
    directory_restarts_observed: u64,
    /// Weak handles to paired [`DirectoryVersionWatcher`] instances notified outside `state` when
    /// `directory_epoch` changes.
    restart_listeners: Vec<Weak<WatcherShared>>,
}

/// Apply the single epoch-scoped version rule to `st` under its write lock.
///
/// Known and accepted: an answer from an old epoch that arrives after a new epoch was adopted
/// flips the view back, and the next new-epoch answer flips it forward again; this is bounded by
/// the answers in flight when the API restarted, and each flip is counted.
fn record_epoch_version(
    st: &mut DirectoryCacheState,
    epoch: u64,
    version: u64,
) -> Option<(u64, Vec<Arc<WatcherShared>>)> {
    match st.directory_epoch {
        None => {
            st.directory_epoch = Some(epoch);
            st.directory_version = version;
            None
        }
        Some(current) if current == epoch => {
            if version > st.directory_version {
                st.directory_version = version;
            }
            None
        }
        Some(_) => {
            st.directory_epoch = Some(epoch);
            st.directory_version = version;
            st.applied_version_by_service.clear();
            st.by_host.clear();
            st.directory_restarts_observed += 1;
            let new_gen = st.directory_restarts_observed;
            let mut listeners = Vec::new();
            st.restart_listeners.retain(|weak| {
                if let Some(shared) = weak.upgrade() {
                    listeners.push(shared);
                    true
                } else {
                    false
                }
            });
            Some((new_gen, listeners))
        }
    }
}

fn notify_directory_restart(restart: Option<(u64, Vec<Arc<WatcherShared>>)>) -> bool {
    let Some((new_gen, listeners)) = restart else {
        return false;
    };
    for listener in listeners {
        on_directory_restart(&listener, new_gen);
    }
    true
}

/// HTTP-backed [`IngressDirectory`] and [`AcmeChallengeLookup`] talking to `rvisor-infra-api`.
pub struct ApiIngressDirectory {
    config: ApiIngressDirectoryConfig,
    client: HttpApiClient,
    state: RwLock<DirectoryCacheState>,
}

impl ApiIngressDirectory {
    pub fn new(config: ApiIngressDirectoryConfig) -> Self {
        let client = HttpApiClient::new(config.client.clone());
        Self {
            config,
            client,
            state: RwLock::new(DirectoryCacheState {
                by_host: HashMap::new(),
                pools_by_service: HashMap::new(),
                single_job_services: HashSet::new(),
                applied_version_by_service: HashMap::new(),
                hostnames_by_service: HashMap::new(),
                directory_epoch: None,
                directory_version: 0,
                directory_restarts_observed: 0,
                restart_listeners: Vec::new(),
            }),
        }
    }

    /// Register a caller-owned [`ServicePool`] for `pool.service_id()` so every subsequent
    /// applied lookup for that service reconciles this same `Arc<ServicePool>` in place.
    ///
    /// Returns [`ApiClientError::InvalidInput`] if `pool.service_id()` is empty or a pool is
    /// already present for that service (whether adopted earlier or created by a prior lookup).
    ///
    /// Every lookup targeting `pool.service_id()` must match `pool.tenant_id()`. A mismatched
    /// lookup fails closed with [`IngressResolveError::NotFound`] without mutating the adopted
    /// pool.
    pub fn adopt_service_pool(&self, pool: Arc<ServicePool>) -> Result<(), ApiClientError> {
        let service_id = pool.service_id();
        if service_id.trim().is_empty() {
            return Err(ApiClientError::InvalidInput(
                "cannot adopt service pool with empty service_id".into(),
            ));
        }
        let mut st = self.state.write().unwrap();
        if st.pools_by_service.contains_key(service_id) {
            return Err(ApiClientError::InvalidInput(format!(
                "service pool already registered for `{service_id}`"
            )));
        }
        st.pools_by_service.insert(service_id.to_owned(), pool);
        Ok(())
    }

    /// Return the current observed `directory_epoch` from `rvisor-infra-api`, if any.
    pub fn directory_epoch(&self) -> Option<u64> {
        self.state.read().unwrap().directory_epoch
    }

    /// Return the latest observed `directory_version` from `rvisor-infra-api`.
    pub fn directory_version(&self) -> u64 {
        self.state.read().unwrap().directory_version
    }

    /// Return the number of `directory_epoch` changes observed by this directory client.
    pub fn directory_restarts_observed(&self) -> u64 {
        self.state.read().unwrap().directory_restarts_observed
    }

    /// Record an observed `(directory_epoch, directory_version)` pair, returning `true` if the
    /// epoch changed and reset directory state.
    pub fn observe_directory_version(&self, epoch: u64, version: u64) -> bool {
        let restart = {
            let mut st = self.state.write().unwrap();
            record_epoch_version(&mut st, epoch, version)
        };
        notify_directory_restart(restart)
    }

    fn observe_stamp(&self, stamp: Option<(u64, u64)>) {
        if let Some((epoch, ver)) = stamp {
            self.observe_directory_version(epoch, ver);
        }
    }

    fn directory_state_snapshot(&self) -> (u64, Option<u64>, u64) {
        let st = self.state.read().unwrap();
        (
            st.directory_restarts_observed,
            st.directory_epoch,
            st.directory_version,
        )
    }

    fn register_restart_listener(&self, listener: Weak<WatcherShared>) -> u64 {
        let mut st = self.state.write().unwrap();
        st.restart_listeners.retain(|w| w.strong_count() > 0);
        st.restart_listeners.push(listener);
        st.directory_restarts_observed
    }

    /// Return the sorted `service_id`s of the replica pools in `pools_by_service`. The pools of
    /// single-job routes are left out: the wake route knows no such service.
    pub fn replica_pool_service_ids(&self) -> Vec<String> {
        let st = self.state.read().unwrap();
        let mut ids: Vec<String> = st
            .pools_by_service
            .keys()
            .filter(|id| !st.single_job_services.contains(*id))
            .cloned()
            .collect();
        drop(st);
        ids.sort();
        ids
    }

    /// Return the number of currently cached hostname entries (positive + negative).
    pub fn cache_len(&self) -> usize {
        self.state.read().unwrap().by_host.len()
    }

    /// Return a non-expired cached [`ApiIngressLookup`] for `hostname`, if present.
    pub fn cached_lookup(&self, hostname: &str) -> Option<ApiIngressLookup> {
        let key = normalize_cache_key(hostname)?;
        let now = Instant::now();
        let st = self.state.read().unwrap();
        match st.by_host.get(&key) {
            Some(CachedLookupEntry::Positive {
                raw, expires_at, ..
            }) if now < *expires_at => Some((**raw).clone()),
            _ => None,
        }
    }

    /// Invalidate a single hostname from the lookup cache.
    ///
    /// Live [`ServicePool`] instances are preserved so the next refresh reconciles them in-place.
    pub fn invalidate_hostname(&self, host: &str) {
        let Some(key) = normalize_cache_key(host) else {
            return;
        };
        self.state.write().unwrap().by_host.remove(&key);
    }

    /// Invalidate all cached hostnames mapped to `service_id`, returning those hostnames.
    ///
    /// Live [`ServicePool`] instances are preserved so subsequent refreshes reconcile in-place.
    pub fn invalidate_service(&self, service_id: &str) -> Vec<String> {
        let mut st = self.state.write().unwrap();
        let hosts: Vec<String> = st
            .hostnames_by_service
            .get(service_id)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();
        for host in &hosts {
            st.by_host.remove(host);
        }
        hosts
    }

    /// Invalidate every cached hostname entry while preserving live [`ServicePool`] instances.
    pub fn invalidate_all(&self) {
        self.state.write().unwrap().by_host.clear();
    }

    /// Query `GET /v1/ingress/lookup?host=<key>` without observing the version yet so callers can
    /// atomically reset (on epoch change) and apply the response in one write-lock section.
    fn fetch_lookup_raw(&self, key: &str) -> Result<ApiIngressLookup, ApiClientError> {
        let path = format!("/v1/ingress/lookup?host={}", percent_encode_query(key));
        let resp = self.client.request(
            "GET",
            &path,
            None,
            self.config.client.bearer_token.as_deref(),
            self.config.client.io_timeout,
        )?;

        if resp.status == 200 {
            return parse_ingress_lookup(
                &resp.body,
                self.config.default_reported_load_max_staleness_ms,
                self.config.default_drain_timeout_ms,
                self.config.data_prefix_48,
            );
        }

        let (code, stamp) = parse_error_envelope(&resp.body)?;
        Err(api_error(resp.status, code, stamp))
    }

    /// Query `GET /v1/ingress/lookup?host=<normalized_sni>` directly without consulting the cache.
    ///
    /// Updates the tracked `(directory_epoch, directory_version)` on both `200 OK` and
    /// deterministic `4xx` responses.
    pub fn lookup_raw(&self, hostname: &str) -> Result<ApiIngressLookup, ApiClientError> {
        let key = normalize_cache_key(hostname)
            .ok_or_else(|| ApiClientError::InvalidInput("empty hostname".into()))?;
        let result = self.fetch_lookup_raw(&key);
        match &result {
            Ok(lookup) => {
                self.observe_directory_version(lookup.directory_epoch, lookup.directory_version);
            }
            Err(ApiClientError::ApiError {
                directory_epoch,
                directory_version,
                ..
            }) => self.observe_stamp(directory_epoch.zip(*directory_version)),
            Err(_) => {}
        }
        result
    }

    /// Query `GET /v1/ingress/acme/{host}/{token}` for an active ACME HTTP-01 challenge response.
    ///
    /// Returns `Ok(Some(key_authorization))` on `200 OK` and `Ok(None)` on `404 Not Found`.
    pub fn lookup_acme_http01(
        &self,
        host: &str,
        token: &str,
    ) -> Result<Option<String>, ApiClientError> {
        let normalized_host = normalize_hostname(host)
            .map_err(|_| ApiClientError::InvalidInput(format!("invalid acme host `{host}`")))?;
        if !is_valid_acme_token(token) {
            return Err(ApiClientError::InvalidInput(format!(
                "invalid acme token `{token}`"
            )));
        }

        let path = format!("/v1/ingress/acme/{normalized_host}/{token}");
        let resp = self.client.request(
            "GET",
            &path,
            None,
            self.config.client.bearer_token.as_deref(),
            self.config.client.io_timeout,
        )?;

        if resp.status == 404 {
            let (_, stamp) = parse_error_envelope(&resp.body)?;
            self.observe_stamp(stamp);
            return Ok(None);
        }

        if resp.status != 200 {
            let (code, stamp) = parse_error_envelope(&resp.body)?;
            self.observe_stamp(stamp);
            return Err(api_error(resp.status, code, stamp));
        }

        let val = json::parse_bytes(&resp.body)?;
        let obj = val.as_object().ok_or_else(|| {
            ApiClientError::InvalidResponse("acme response is not a JSON object".into())
        })?;
        let stamp = optional_directory_stamp(obj)?;
        let key_auth = required_str(obj, "key_authorization")?;
        if key_auth.is_empty() {
            return Err(ApiClientError::InvalidResponse(
                "acme `key_authorization` is empty".into(),
            ));
        }
        self.observe_stamp(stamp);
        Ok(Some(key_auth.to_owned()))
    }

    /// Query `GET /v1/internal/aliases?network_id=<u64>&alias=<name>` to resolve a private
    /// network service alias to its [`JobId`].
    ///
    /// Returns `Ok(Some(job_id))` on `200 OK` and `Ok(None)` on `404 Not Found`.
    pub fn lookup_network_alias(
        &self,
        network_id: u64,
        alias: &str,
    ) -> Result<Option<JobId>, ApiClientError> {
        Ok(self
            .lookup_network_alias_with_owner(network_id, alias)?
            .map(|(_, job_id)| job_id))
    }

    /// Alias for [`Self::lookup_network_alias`].
    pub fn lookup_alias(
        &self,
        network_id: u64,
        alias: &str,
    ) -> Result<Option<JobId>, ApiClientError> {
        self.lookup_network_alias(network_id, alias)
    }

    /// Query `GET /v1/internal/aliases?network_id=<u64>&alias=<name>` and return both the
    /// optional owning `tenant_id` (always returned by `rvisor-infra-api`) and target [`JobId`].
    pub fn lookup_network_alias_with_owner(
        &self,
        network_id: u64,
        alias: &str,
    ) -> Result<Option<(Option<TenantId>, JobId)>, ApiClientError> {
        let trimmed = alias.trim();
        if trimmed.is_empty() {
            return Err(ApiClientError::InvalidInput("empty network alias".into()));
        }
        let path = format!(
            "/v1/internal/aliases?network_id={network_id}&alias={}",
            percent_encode_query(trimmed)
        );
        let resp = self.client.request(
            "GET",
            &path,
            None,
            self.config.client.bearer_token.as_deref(),
            self.config.client.io_timeout,
        )?;

        if resp.status == 404 {
            let (_, stamp) = parse_error_envelope(&resp.body)?;
            self.observe_stamp(stamp);
            return Ok(None);
        }
        if resp.status != 200 {
            let (code, stamp) = parse_error_envelope(&resp.body)?;
            self.observe_stamp(stamp);
            return Err(api_error(resp.status, code, stamp));
        }

        let val = json::parse_bytes(&resp.body)?;
        let obj = val.as_object().ok_or_else(|| {
            ApiClientError::InvalidResponse("alias response is not a JSON object".into())
        })?;
        let stamp = optional_directory_stamp(obj)?;
        let owner_tenant_id = optional_u64(obj, "tenant_id")?;
        let job_id_str = required_str(obj, "job_id")?;
        let job_id = parse_job_id(job_id_str)?;
        self.observe_stamp(stamp);
        Ok(Some((owner_tenant_id, job_id)))
    }

    /// Return a snapshot of all known normalized hostnames registered for `service_id`.
    fn hostnames_for_service(&self, service_id: &str) -> Vec<String> {
        self.state
            .read()
            .unwrap()
            .hostnames_by_service
            .get(service_id)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Query `GET /v1/ingress/lookup` for `hostname` without consulting the cache, applying the
    /// result to the cache and live pool under the monotonic version rule.
    ///
    /// Returns `Ok(resolved)` or a definitive negative error (`NotFound`,
    /// `ReservedPlatformDomain`, `CustomDomainUnverified`, `CustomDomainRevoked`) when the API
    /// returned a definitive answer, or `Err(IngressResolveError::Unavailable)` on a transient
    /// failure (5xx, transport error, or non-scoped auth failure that is not cached).
    pub fn refresh_hostname(&self, hostname: &str) -> Result<ResolvedService, IngressResolveError> {
        let Some(key) = normalize_cache_key(hostname) else {
            return Err(IngressResolveError::NotFound);
        };
        self.fetch_and_apply_hostname(&key)
    }

    /// Reconcile a fresh [`ApiIngressLookup`] into the cache and live [`ServicePool`] map.
    fn apply_lookup_to_cache(
        &self,
        cache_key: &str,
        lookup: ApiIngressLookup,
    ) -> Result<ResolvedService, IngressResolveError> {
        let now = Instant::now();

        // Fail-closed checks even on HTTP 200 if server marks routable=false or custom domain unverified.
        let fail_closed = if !lookup.routable {
            Some(match lookup.ownership_state {
                ApiOwnershipState::PendingOwnership => IngressResolveError::CustomDomainUnverified,
                ApiOwnershipState::Revoked => IngressResolveError::CustomDomainRevoked,
                _ => IngressResolveError::NotFound,
            })
        } else if lookup.domain_kind == ApiDomainKind::Custom
            && lookup.ownership_state != ApiOwnershipState::Verified
        {
            Some(match lookup.ownership_state {
                ApiOwnershipState::Revoked => IngressResolveError::CustomDomainRevoked,
                _ => IngressResolveError::CustomDomainUnverified,
            })
        } else {
            None
        };
        if let Some(err) = fail_closed {
            let svc_id = lookup.target.service_id();
            self.store_negative_cache(
                cache_key,
                Some(svc_id.as_ref()),
                err.clone(),
                Some((lookup.directory_epoch, lookup.directory_version)),
                now,
            );
            return Err(err);
        }

        let now_ms = current_unix_ms();
        let (resolved, restart) = {
            let mut st = self.state.write().unwrap();
            let restart =
                record_epoch_version(&mut st, lookup.directory_epoch, lookup.directory_version);

            let host_has_newer = st
                .by_host
                .get(cache_key)
                .and_then(CachedLookupEntry::directory_version)
                .is_some_and(|v| v > lookup.directory_version);

            let (service_id, tenant_id, policy, scale_from_zero) = match &lookup.target {
                ApiIngressTarget::ReplicaPool(t) => (
                    t.service_id.clone(),
                    t.tenant_id,
                    t.balancing_policy.clone(),
                    t.scale_from_zero,
                ),
                ApiIngressTarget::SingleJob(_) => (
                    lookup.target.service_id().into_owned(),
                    lookup.tenant_id,
                    BalancingPolicy::RoundRobin,
                    false,
                ),
            };

            if st
                .pools_by_service
                .get(&service_id)
                .is_some_and(|existing| existing.tenant_id() != tenant_id)
            {
                // Fail closed without mutating the existing pool, recording `cache_key` under
                // `hostnames_by_service`, or advancing `applied_version_by_service`.
                if !host_has_newer && make_room(&mut st.by_host, cache_key, now) {
                    st.by_host.insert(
                        cache_key.to_owned(),
                        CachedLookupEntry::Negative {
                            error: IngressResolveError::NotFound,
                            directory_version: Some(lookup.directory_version),
                            expires_at: now + self.config.negative_ttl,
                        },
                    );
                }
                drop(st);
                notify_directory_restart(restart);
                return Err(IngressResolveError::NotFound);
            }

            st.hostnames_by_service
                .entry(service_id.clone())
                .or_default()
                .insert(cache_key.to_owned());

            let service_has_newer = st
                .applied_version_by_service
                .get(&service_id)
                .is_some_and(|&v| lookup.directory_version < v);

            let (resolved, should_cache) = if service_has_newer {
                let resolved = if host_has_newer
                    && let Some(CachedLookupEntry::Positive { resolved, .. }) =
                        st.by_host.get(cache_key)
                {
                    resolved.clone()
                } else {
                    let pool = match st.pools_by_service.get(&service_id) {
                        Some(existing) => Arc::clone(existing),
                        None => Arc::new(ServicePool::new(
                            service_id.clone(),
                            tenant_id,
                            policy,
                            scale_from_zero,
                        )),
                    };
                    ResolvedService {
                        service_id,
                        tenant_id,
                        exposure: lookup.exposure_mode,
                        matched_hostname: lookup.hostname.clone(),
                        is_custom_domain: lookup.domain_kind == ApiDomainKind::Custom,
                        cert_id: lookup.cert_id,
                        pool,
                    }
                };
                (resolved, false)
            } else {
                let pool = match st.pools_by_service.get(&service_id) {
                    Some(existing) => {
                        let pool = Arc::clone(existing);
                        if matches!(&lookup.target, ApiIngressTarget::ReplicaPool(_)) {
                            pool.set_policy(policy);
                            pool.set_scale_from_zero(scale_from_zero);
                        }
                        pool
                    }
                    None => {
                        let pool = Arc::new(ServicePool::new(
                            service_id.clone(),
                            tenant_id,
                            policy,
                            scale_from_zero,
                        ));
                        st.pools_by_service
                            .insert(service_id.clone(), Arc::clone(&pool));
                        pool
                    }
                };

                match &lookup.target {
                    ApiIngressTarget::ReplicaPool(target) => {
                        pool.set_hold_settings(
                            target.hold_timeout_ms.map(Duration::from_millis),
                            target.max_held.map(|n| n as usize),
                        );
                        reconcile_replica_pool(&pool, target, now_ms);
                        st.single_job_services.remove(&service_id);
                    }
                    ApiIngressTarget::SingleJob(target) => {
                        reconcile_single_job_pool(&pool, target);
                        st.single_job_services.insert(service_id.clone());
                    }
                }
                st.applied_version_by_service
                    .insert(service_id.clone(), lookup.directory_version);

                let resolved = ResolvedService {
                    service_id,
                    tenant_id,
                    exposure: lookup.exposure_mode,
                    matched_hostname: lookup.hostname.clone(),
                    is_custom_domain: lookup.domain_kind == ApiDomainKind::Custom,
                    cert_id: lookup.cert_id,
                    pool,
                };
                (resolved, !host_has_newer)
            };

            if should_cache {
                let expires_at = now + self.config.positive_ttl;
                // A positive entry is a real route, so it is stored even when the sweep frees nothing.
                make_room(&mut st.by_host, cache_key, now);
                st.by_host.insert(
                    cache_key.to_owned(),
                    CachedLookupEntry::Positive {
                        resolved: resolved.clone(),
                        directory_version: lookup.directory_version,
                        raw: Box::new(lookup),
                        expires_at,
                    },
                );
            }
            (resolved, restart)
        };
        notify_directory_restart(restart);
        Ok(resolved)
    }

    /// A fresh positive or negative cache entry for a normalized `key`, without network I/O.
    fn cached_resolution(&self, key: &str) -> Option<Result<ResolvedService, IngressResolveError>> {
        let now = Instant::now();
        let st = self.state.read().unwrap();
        match st.by_host.get(key)? {
            CachedLookupEntry::Positive {
                resolved,
                expires_at,
                ..
            } if now < *expires_at => Some(Ok(resolved.clone())),
            CachedLookupEntry::Negative {
                error, expires_at, ..
            } if now < *expires_at => Some(Err(error.clone())),
            _ => None,
        }
    }

    fn store_negative_cache(
        &self,
        cache_key: &str,
        service_id: Option<&str>,
        error: IngressResolveError,
        stamp: Option<(u64, u64)>,
        now: Instant,
    ) {
        let restart = {
            let mut st = self.state.write().unwrap();
            let restart = stamp.and_then(|(epoch, ver)| record_epoch_version(&mut st, epoch, ver));
            let stale = stamp.is_some_and(|(_, ver)| {
                let host_has_newer = st
                    .by_host
                    .get(cache_key)
                    .and_then(CachedLookupEntry::directory_version)
                    .is_some_and(|existing_ver| existing_ver > ver);
                let service_has_newer = service_id.is_some_and(|svc| {
                    st.applied_version_by_service
                        .get(svc)
                        .is_some_and(|&applied_ver| ver < applied_ver)
                });
                host_has_newer || service_has_newer
            });
            if !stale && make_room(&mut st.by_host, cache_key, now) {
                st.by_host.insert(
                    cache_key.to_owned(),
                    CachedLookupEntry::Negative {
                        error,
                        directory_version: stamp.map(|(_, ver)| ver),
                        expires_at: now + self.config.negative_ttl,
                    },
                );
            }
            restart
        };
        notify_directory_restart(restart);
    }

    /// Query the API directly for normalized `key` outside any cache lock and apply the result.
    fn fetch_and_apply_hostname(&self, key: &str) -> Result<ResolvedService, IngressResolveError> {
        match self.fetch_lookup_raw(key) {
            Ok(lookup) => self.apply_lookup_to_cache(key, lookup),
            Err(ApiClientError::ApiError {
                status: 403,
                ref code,
                directory_epoch,
                directory_version,
            }) if code == "forbidden" => {
                let stamp = directory_epoch.zip(directory_version);
                if self
                    .config
                    .client
                    .bearer_token
                    .as_deref()
                    .is_some_and(|t| t.starts_with("rvrt_"))
                {
                    // A scoped router token (`rvrt_...`) receives `403 forbidden` for any host
                    // outside its `(tenant_id, service_id)` scope (unknown, unverified, revoked,
                    // or another service), while a revoked/invalid token receives `401`.
                    self.store_negative_cache(
                        key,
                        None,
                        IngressResolveError::NotFound,
                        stamp,
                        Instant::now(),
                    );
                    Err(IngressResolveError::NotFound)
                } else {
                    // Auth/RBAC rejection (e.g., wrong bearer token): fail closed without
                    // misclassifying as `CustomDomainUnverified` or polluting the negative cache.
                    if let Some((epoch, ver)) = stamp {
                        self.observe_directory_version(epoch, ver);
                    }
                    Err(IngressResolveError::Unavailable)
                }
            }
            Err(ApiClientError::ApiError {
                status,
                code,
                directory_epoch,
                directory_version,
            }) if matches!(status, 400 | 403 | 404) => {
                let mapped = map_lookup_error(status, &code);
                self.store_negative_cache(
                    key,
                    None,
                    mapped.clone(),
                    directory_epoch.zip(directory_version),
                    Instant::now(),
                );
                Err(mapped)
            }
            Err(ApiClientError::ApiError {
                directory_epoch: Some(epoch),
                directory_version: Some(ver),
                ..
            }) => {
                self.observe_directory_version(epoch, ver);
                Err(IngressResolveError::Unavailable)
            }
            Err(_) => {
                // Fail closed on transient 5xx / transport / malformed errors without polluting
                // negative cache.
                Err(IngressResolveError::Unavailable)
            }
        }
    }
}

impl IngressDirectory for ApiIngressDirectory {
    fn resolve_hostname(&self, hostname: &str) -> Result<ResolvedService, IngressResolveError> {
        let Some(key) = normalize_cache_key(hostname) else {
            return Err(IngressResolveError::NotFound);
        };

        if let Some(hit) = self.cached_resolution(&key) {
            return hit;
        }

        // Cache miss / expired: query API outside any cache lock.
        self.fetch_and_apply_hostname(&key)
    }

    fn get_service_pool(&self, service_id: &str) -> Option<Arc<ServicePool>> {
        self.state
            .read()
            .unwrap()
            .pools_by_service
            .get(service_id)
            .cloned()
    }

    fn resolve_hostname_cached(
        &self,
        hostname: &str,
    ) -> Option<Result<ResolvedService, IngressResolveError>> {
        match normalize_cache_key(hostname) {
            Some(key) => self.cached_resolution(&key),
            None => Some(Err(IngressResolveError::NotFound)),
        }
    }
}

impl AcmeChallengeLookup for ApiIngressDirectory {
    fn lookup_challenge(&self, host: Option<&str>, token: &str) -> Option<String> {
        let host = host?;
        self.lookup_acme_http01(host, token).ok().flatten()
    }
}

/// Reconcile a live [`ServicePool`] against a fresh [`ApiReplicaPoolTarget`] snapshot:
/// - removes replicas that disappeared from the API response,
/// - adds/activates healthy replicas,
/// - marks draining replicas via [`ServicePool::begin_replica_drain`] (or inserts newly-draining
///   replicas atomically without an active window),
/// - marks unhealthy replicas ineligible without discarding active leases,
/// - updates guest-reported load scores,
/// - preserves existing `Arc<ReplicaRuntime>` and active `InFlightLease` counters!
fn reconcile_replica_pool(pool: &ServicePool, target: &ApiReplicaPoolTarget, now_ms: u64) {
    let drain_timeout = Duration::from_millis(target.drain_timeout_ms);
    let mut desired_ids: HashSet<JobId> = HashSet::with_capacity(target.replicas.len());
    for rep in &target.replicas {
        desired_ids.insert(rep.job_id);
    }

    // Track which replicas already exist in the pool before reconciliation.
    let existing_snapshot = pool.replica_snapshot();
    let mut existing_ids: HashSet<JobId> = HashSet::with_capacity(existing_snapshot.len());
    for (existing_id, _, _) in existing_snapshot {
        if !desired_ids.contains(&existing_id) {
            pool.remove_replica(existing_id);
        } else {
            existing_ids.insert(existing_id);
        }
    }

    for rep in &target.replicas {
        match rep.state {
            ApiReplicaState::Healthy => {
                pool.upsert_replica_state(rep.job_id, rep.endpoint, true, None);
            }
            ApiReplicaState::Draining => {
                if existing_ids.contains(&rep.job_id) {
                    // Existing replica transitioning to draining: keep its live ReplicaRuntime
                    // (and any active InFlightLease) and mark it draining via begin_replica_drain.
                    pool.upsert_replica_state(rep.job_id, rep.endpoint, true, Some(drain_timeout));
                    pool.begin_replica_drain(rep.job_id, drain_timeout);
                } else {
                    // Newly observed replica already in draining state: insert directly as draining
                    // so no concurrent request can ever select it during a race window.
                    pool.upsert_replica_state(rep.job_id, rep.endpoint, true, Some(drain_timeout));
                }
            }
            ApiReplicaState::Unhealthy => {
                if existing_ids.contains(&rep.job_id) {
                    pool.upsert_replica_state(rep.job_id, rep.endpoint, false, None);
                    pool.set_replica_health(rep.job_id, ReplicaHealth::Unhealthy);
                } else {
                    pool.upsert_replica_state(rep.job_id, rep.endpoint, false, None);
                }
            }
        }

        if let Some(score) = rep.reported_load_score {
            pool.update_reported_load(rep.job_id, score, now_ms);
        }
    }
}

fn reconcile_single_job_pool(pool: &ServicePool, target: &ApiSingleJobTarget) {
    for (existing_id, _, _) in pool.replica_snapshot() {
        if existing_id != target.job_id || target.endpoint.is_none() {
            pool.remove_replica(existing_id);
        }
    }
    if let Some(endpoint) = target.endpoint {
        pool.add_replica(target.job_id, endpoint);
    }
}

fn map_lookup_error(status: u16, code: &str) -> IngressResolveError {
    match (status, code) {
        (403, "reserved_domain") => IngressResolveError::ReservedPlatformDomain,
        (403, "domain_not_verified") => IngressResolveError::CustomDomainUnverified,
        (403, "domain_revoked") => IngressResolveError::CustomDomainRevoked,
        (403, _) => IngressResolveError::CustomDomainUnverified,
        _ => IngressResolveError::NotFound,
    }
}

// ===========================================================================
// 4. `DirectoryVersionWatcher` & `ApiReplicaWakeup`: Non-Blocking Wakeup
// ===========================================================================

/// Path of the control plane's non-blocking wakeup / load-report endpoint.
pub(crate) const INGRESS_WAKEUP_PATH: &str = "/v1/internal/ingress/wakeup";

/// Upper bound on how long a wake demand entry lives at the control plane
/// (`rvisor-infra-api` clamps `timeout_ms` on `POST /v1/internal/ingress/wakeup` to 60 s).
pub const MAX_WAKE_DEMAND_TTL: Duration = Duration::from_secs(60);

/// Path of the control plane's directory version long-poll endpoint.
pub const INGRESS_VERSION_PATH: &str = "/v1/internal/ingress/version";

/// Upper bound on `timeout_ms` for `GET /v1/internal/ingress/version` (30 s).
pub const MAX_VERSION_POLL_TIMEOUT: Duration = Duration::from_secs(30);

const DEFAULT_VERSION_RETRY_AFTER: Duration = Duration::from_secs(1);
const MAX_VERSION_RETRY_AFTER: Duration = Duration::from_secs(5);
const MIN_VERSION_RETRY_AFTER: Duration = Duration::from_millis(50);

/// Callback invoked with a `service_id` after [`DirectoryVersionWatcher`] refreshes it,
/// always outside every watcher and directory lock.
pub type DirectoryRefreshCallback = Arc<dyn Fn(&str) + Send + Sync>;

struct WatchedService {
    deadline: Instant,
    refreshed_at: Option<u64>,
    needs_retry: bool,
}

struct WatcherState {
    watched: HashMap<String, WatchedService>,
    stopped: bool,
    active_stream: Option<TcpStream>,
    active_poll: Option<(u64, Instant)>,
    restart_poll: bool,
    next_retry_at: Option<Instant>,
    restart_gen: u64,
    last_restart_at: Option<Instant>,
    on_refresh: Option<DirectoryRefreshCallback>,
}

impl WatcherState {
    fn request_poll_restart(&mut self) -> Option<TcpStream> {
        self.restart_poll = true;
        self.active_stream.take()
    }

    fn clear_retry_if_idle(&mut self) {
        if !self.watched.values().any(|entry| entry.needs_retry) {
            self.next_retry_at = None;
        }
    }
}

struct WatcherShared {
    config: ApiClientConfig,
    directory: Arc<ApiIngressDirectory>,
    state: Mutex<WatcherState>,
    cv: Condvar,
}

fn on_directory_restart(shared: &WatcherShared, new_gen: u64) {
    let stream_to_abort = {
        let mut st = shared.state.lock().unwrap();
        if st.stopped || new_gen <= st.restart_gen {
            return;
        }
        st.restart_gen = new_gen;
        for entry in st.watched.values_mut() {
            entry.refreshed_at = None;
            entry.needs_retry = true;
        }
        let now = Instant::now();
        st.next_retry_at = match st.last_restart_at {
            Some(prev) if now.saturating_duration_since(prev) < MIN_VERSION_RETRY_AFTER => {
                Some(prev + MIN_VERSION_RETRY_AFTER)
            }
            _ => {
                st.last_restart_at = Some(now);
                None
            }
        };
        shared.cv.notify_all();
        if st.active_poll.is_some() {
            st.request_poll_restart()
        } else {
            None
        }
    };
    if let Some(stream) = stream_to_abort {
        let _ = stream.shutdown(Shutdown::Both);
    }
}

/// One per-process long-poller on `GET /v1/internal/ingress/version` paired with an
/// [`ApiIngressDirectory`].
///
/// While at least one service is watched, a single background thread long-polls the version
/// endpoint and refreshes every watched service when the directory version advances (or after a
/// bounded `Retry-After` delay when the long-poll fails). When no services are watched the thread
/// stays parked and sends no requests. Dropping the watcher shuts down any in-flight poll and
/// joins the background thread.
pub struct DirectoryVersionWatcher {
    shared: Arc<WatcherShared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl DirectoryVersionWatcher {
    pub fn new(config: ApiClientConfig, directory: Arc<ApiIngressDirectory>) -> Self {
        let shared = Arc::new(WatcherShared {
            config,
            directory,
            state: Mutex::new(WatcherState {
                watched: HashMap::new(),
                stopped: false,
                active_stream: None,
                active_poll: None,
                restart_poll: false,
                next_retry_at: None,
                restart_gen: 0,
                last_restart_at: None,
                on_refresh: None,
            }),
            cv: Condvar::new(),
        });
        let restart_gen = shared
            .directory
            .register_restart_listener(Arc::downgrade(&shared));
        {
            let mut st = shared.state.lock().unwrap();
            st.restart_gen = st.restart_gen.max(restart_gen);
        }
        Self {
            shared,
            thread: Mutex::new(None),
        }
    }

    pub fn with_on_refresh(self, cb: DirectoryRefreshCallback) -> Self {
        self.set_on_refresh(cb);
        self
    }

    pub fn set_on_refresh(&self, cb: DirectoryRefreshCallback) {
        self.shared.state.lock().unwrap().on_refresh = Some(cb);
    }

    /// Register interest in `service_id` until `deadline`. If `service_id` is already actively
    /// watched, extends its deadline while preserving its recorded `refreshed_at`.
    ///
    /// A newly watched service is polled for only after its first [`Self::refresh_service`]
    /// records a baseline `refreshed_at` (or marks it for retry on transient lookup failure);
    /// [`ApiReplicaWakeup::ensure_replica`] is the caller that pairs `watch` with
    /// `refresh_service`.
    pub fn watch(&self, service_id: &str, deadline: Instant) {
        let stream_to_abort = {
            let mut st = self.shared.state.lock().unwrap();
            if st.stopped {
                return;
            }
            let now = Instant::now();
            let mut reset_entry = false;
            st.watched
                .entry(service_id.to_owned())
                .and_modify(|entry| {
                    if entry.deadline <= now {
                        entry.deadline = deadline;
                        entry.refreshed_at = None;
                        entry.needs_retry = false;
                        reset_entry = true;
                    } else if deadline > entry.deadline {
                        entry.deadline = deadline;
                    }
                })
                .or_insert(WatchedService {
                    deadline,
                    refreshed_at: None,
                    needs_retry: false,
                });
            if reset_entry {
                st.clear_retry_if_idle();
            }
            self.shared.cv.notify_all();
            if reset_entry && st.active_poll.is_some() {
                st.request_poll_restart()
            } else {
                None
            }
        };
        if let Some(stream) = stream_to_abort {
            let _ = stream.shutdown(Shutdown::Both);
        }
        self.ensure_thread_started();
    }

    /// Number of currently watched services with unexpired deadlines.
    pub fn watched_count(&self) -> usize {
        let now = Instant::now();
        let st = self.shared.state.lock().unwrap();
        st.watched.values().filter(|e| e.deadline > now).count()
    }

    /// Return `true` if `service_id` is currently watched and its deadline has not elapsed.
    pub fn is_watching(&self, service_id: &str) -> bool {
        let now = Instant::now();
        let st = self.shared.state.lock().unwrap();
        st.watched.get(service_id).is_some_and(|e| e.deadline > now)
    }

    /// Re-resolve known hostnames for `service_id` bypassing the lookup cache, updating its
    /// per-service `refreshed_at` (or removing it from the watch set if a ready replica is now
    /// present, or marking it for retry on transient lookup failure), then invoke the refresh
    /// callback outside every lock.
    pub fn refresh_service(&self, service_id: &str) {
        refresh_one_service(&self.shared, service_id);
    }

    /// Stop the watcher thread, aborting any in-flight long-poll, and join it.
    pub fn stop(&self) {
        let active = {
            let mut st = self.shared.state.lock().unwrap();
            st.stopped = true;
            self.shared.cv.notify_all();
            st.active_stream.take()
        };
        if let Some(stream) = active {
            let _ = stream.shutdown(Shutdown::Both);
        }
        let handle = self.thread.lock().unwrap().take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }

    fn ensure_thread_started(&self) {
        let mut slot = self.thread.lock().unwrap();
        if slot.is_some() || self.shared.state.lock().unwrap().stopped {
            return;
        }
        let shared = Arc::clone(&self.shared);
        if let Ok(handle) = thread::Builder::new()
            .name("rvisor-dir-version-watch".into())
            .spawn(move || watcher_loop(shared))
        {
            *slot = Some(handle);
        }
    }
}

impl Drop for DirectoryVersionWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

enum VersionPollOutcome {
    Stamp { epoch: u64, version: u64 },
    Restart,
    Stopped,
    Error { retry_after: Option<u64> },
}

enum BackoffResult {
    Ready,
    Restart,
    NoWatchesLeft,
    Stopped,
}

enum WatcherStep {
    Stopped,
    RetryNeedingRefresh(Vec<String>),
    Poll {
        after: u64,
        poll_timeout: Duration,
        poll_gen: u64,
    },
}

struct ActivePollGuard<'a>(&'a WatcherShared);

impl Drop for ActivePollGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.0.state.lock().unwrap();
        st.active_stream = None;
        st.active_poll = None;
    }
}

fn watcher_loop(shared: Arc<WatcherShared>) {
    let client = HttpApiClient::new(shared.config.clone());
    loop {
        let step = {
            let mut st = shared.state.lock().unwrap();
            loop {
                if st.stopped {
                    break WatcherStep::Stopped;
                }
                let now = Instant::now();
                st.watched.retain(|_, entry| entry.deadline > now);
                let any_needs_retry = st.watched.values().any(|entry| entry.needs_retry);
                if !any_needs_retry {
                    st.next_retry_at = None;
                }
                if any_needs_retry && st.next_retry_at.is_none_or(|retry_at| now >= retry_at) {
                    st.next_retry_at = None;
                    let to_retry: Vec<String> = st
                        .watched
                        .iter()
                        .filter(|(_, entry)| entry.needs_retry)
                        .map(|(service_id, _)| service_id.clone())
                        .collect();
                    break WatcherStep::RetryNeedingRefresh(to_retry);
                }
                let mut min_after: Option<u64> = None;
                let mut max_deadline: Option<Instant> = None;
                for entry in st.watched.values() {
                    if !entry.needs_retry
                        && let Some(ver) = entry.refreshed_at
                    {
                        min_after = Some(min_after.map_or(ver, |m| m.min(ver)));
                        max_deadline =
                            Some(max_deadline.map_or(entry.deadline, |m| m.max(entry.deadline)));
                    }
                }
                if let (Some(after), Some(latest_deadline)) = (min_after, max_deadline) {
                    let mut poll_timeout = latest_deadline
                        .saturating_duration_since(now)
                        .min(MAX_VERSION_POLL_TIMEOUT);
                    if let Some(retry_at) = st.next_retry_at {
                        let until_retry = retry_at
                            .saturating_duration_since(now)
                            .max(Duration::from_millis(1));
                        poll_timeout = poll_timeout.min(until_retry);
                    }
                    st.active_poll = Some((after, now + poll_timeout));
                    st.restart_poll = false;
                    break WatcherStep::Poll {
                        after,
                        poll_timeout,
                        poll_gen: st.restart_gen,
                    };
                }
                let earliest_deadline = st.watched.values().map(|e| e.deadline).min();
                let wake_at = match (st.next_retry_at, earliest_deadline) {
                    (Some(r), Some(d)) => Some(r.min(d)),
                    (r, d) => r.or(d),
                };
                if let Some(wake_at) = wake_at {
                    let wait_for = wake_at.saturating_duration_since(now);
                    let (next, _) = shared.cv.wait_timeout(st, wait_for).unwrap();
                    st = next;
                } else {
                    st = shared.cv.wait(st).unwrap();
                }
            }
        };

        match step {
            WatcherStep::Stopped => return,
            WatcherStep::RetryNeedingRefresh(to_retry) => {
                for service_id in to_retry {
                    if shared.state.lock().unwrap().stopped {
                        return;
                    }
                    refresh_one_service(&shared, &service_id);
                }
            }
            WatcherStep::Poll {
                after,
                poll_timeout,
                poll_gen,
            } => {
                let (dir_gen, dir_epoch, _) = shared.directory.directory_state_snapshot();
                let timeout_ms = duration_to_poll_timeout_ms(poll_timeout);
                let poll_started = Instant::now();
                let outcome = {
                    let _poll_guard = ActivePollGuard(&shared);
                    if dir_gen != poll_gen {
                        thread::yield_now();
                        continue;
                    }
                    poll_directory_version(&client, &shared, dir_epoch, after, timeout_ms)
                };

                match outcome {
                    VersionPollOutcome::Stamp { epoch, version } => {
                        let epoch_changed =
                            shared.directory.observe_directory_version(epoch, version);
                        if epoch_changed {
                            refresh_watched(&shared, None);
                        } else if version > after {
                            refresh_watched(&shared, Some(version));
                        }
                        if epoch_changed || version <= after {
                            let min_wait = poll_timeout.min(MIN_VERSION_RETRY_AFTER);
                            let remaining = min_wait.saturating_sub(poll_started.elapsed());
                            if !remaining.is_zero()
                                && matches!(
                                    wait_backoff(&shared, remaining, None),
                                    BackoffResult::Stopped
                                )
                            {
                                return;
                            }
                        }
                    }
                    VersionPollOutcome::Restart => continue,
                    VersionPollOutcome::Stopped => return,
                    VersionPollOutcome::Error { retry_after } => {
                        let backoff = clamp_retry_after(retry_after);
                        match wait_backoff(&shared, backoff, Some(poll_gen)) {
                            BackoffResult::Stopped => return,
                            BackoffResult::Restart | BackoffResult::NoWatchesLeft => continue,
                            BackoffResult::Ready => refresh_watched(&shared, None),
                        }
                    }
                }
            }
        }
    }
}

fn duration_to_poll_timeout_ms(d: Duration) -> u64 {
    let max_ms = MAX_VERSION_POLL_TIMEOUT.as_millis() as u64;
    let ms = d.as_nanos().div_ceil(1_000_000) as u64;
    ms.clamp(1, max_ms)
}

fn clamp_retry_after(retry_after_secs: Option<u64>) -> Duration {
    match retry_after_secs {
        Some(0) => MIN_VERSION_RETRY_AFTER,
        Some(secs) => Duration::from_secs(secs).min(MAX_VERSION_RETRY_AFTER),
        None => DEFAULT_VERSION_RETRY_AFTER,
    }
}

fn wait_backoff(
    shared: &WatcherShared,
    backoff: Duration,
    break_on_gen: Option<u64>,
) -> BackoffResult {
    let retry_until = Instant::now() + backoff;
    let mut st = shared.state.lock().unwrap();
    loop {
        if st.stopped {
            return BackoffResult::Stopped;
        }
        if break_on_gen.is_some_and(|g| st.restart_gen != g) {
            return BackoffResult::Restart;
        }
        let now = Instant::now();
        st.watched.retain(|_, entry| entry.deadline > now);
        let Some(latest_deadline) = st.watched.values().map(|e| e.deadline).max() else {
            return BackoffResult::NoWatchesLeft;
        };
        if now >= retry_until {
            return BackoffResult::Ready;
        }
        let wait_for = retry_until
            .saturating_duration_since(now)
            .min(latest_deadline.saturating_duration_since(now));
        let (next, _) = shared.cv.wait_timeout(st, wait_for).unwrap();
        st = next;
    }
}

fn poll_directory_version(
    client: &HttpApiClient,
    shared: &WatcherShared,
    epoch: Option<u64>,
    after: u64,
    timeout_ms: u64,
) -> VersionPollOutcome {
    let path = match epoch {
        Some(e) => {
            format!("{INGRESS_VERSION_PATH}?after={after}&timeout_ms={timeout_ms}&epoch={e:016x}")
        }
        None => format!("{INGRESS_VERSION_PATH}?after={after}&timeout_ms={timeout_ms}"),
    };
    let token = shared
        .config
        .signer_token
        .as_deref()
        .or(shared.config.bearer_token.as_deref());
    let io_timeout = shared
        .config
        .io_timeout
        .max(Duration::from_millis(timeout_ms).saturating_add(Duration::from_secs(2)));

    let outcome = match client.request_cancellable("GET", &path, None, token, io_timeout, shared) {
        Some(resp) if resp.status == 200 => match parse_directory_version_response(&resp.body) {
            Ok((epoch, version)) => VersionPollOutcome::Stamp { epoch, version },
            Err(_) => VersionPollOutcome::Error { retry_after: None },
        },
        Some(resp) => VersionPollOutcome::Error {
            retry_after: resp.retry_after_secs,
        },
        None => VersionPollOutcome::Error { retry_after: None },
    };

    let st = shared.state.lock().unwrap();
    if st.stopped {
        VersionPollOutcome::Stopped
    } else if st.restart_poll {
        VersionPollOutcome::Restart
    } else {
        outcome
    }
}

fn parse_directory_version_response(body: &[u8]) -> Result<(u64, u64), ApiClientError> {
    let val = json::parse_bytes(body)?;
    let map = val.as_object().ok_or_else(|| {
        ApiClientError::InvalidResponse("version response is not a JSON object".into())
    })?;
    required_directory_stamp(map)
}

fn refresh_watched(shared: &WatcherShared, older_than: Option<u64>) {
    let snapshot: Vec<String> = {
        let mut st = shared.state.lock().unwrap();
        if st.stopped {
            return;
        }
        let now = Instant::now();
        st.watched.retain(|_, entry| entry.deadline > now);
        if older_than.is_none() {
            st.next_retry_at = None;
        }
        st.watched
            .iter()
            .filter(|(_, entry)| match older_than {
                None => true,
                Some(v) => !entry.needs_retry && entry.refreshed_at.is_none_or(|r| r < v),
            })
            .map(|(service_id, _)| service_id.clone())
            .collect()
    };

    for service_id in snapshot {
        if shared.state.lock().unwrap().stopped {
            return;
        }
        refresh_one_service(shared, &service_id);
    }
}

fn refresh_one_service(shared: &WatcherShared, service_id: &str) {
    if shared.state.lock().unwrap().stopped {
        return;
    }
    let (gen_before, _, ver_before) = shared.directory.directory_state_snapshot();
    let hosts = shared.directory.hostnames_for_service(service_id);
    let mut all_definitive = true;
    for host in &hosts {
        if shared.state.lock().unwrap().stopped {
            return;
        }
        if matches!(
            shared.directory.refresh_hostname(host),
            Err(IngressResolveError::Unavailable)
        ) {
            all_definitive = false;
        }
    }
    let ready = service_has_ready_replica(&shared.directory, service_id);
    let (cb, stream_to_abort) = {
        let mut st = shared.state.lock().unwrap();
        if st.stopped {
            return;
        }
        let mut stream_to_abort = None;
        let restarted = st.restart_gen > gen_before;
        if ready {
            st.watched.remove(service_id);
            st.clear_retry_if_idle();
            shared.cv.notify_all();
        } else if let Some(entry) = st.watched.get_mut(service_id) {
            if restarted {
                // Epoch changed while refreshing and brought no ready replica; discard old-epoch
                // `ver_before` and schedule a bounded retry in the new epoch.
                entry.refreshed_at = None;
                entry.needs_retry = true;
                let retry_at = Instant::now() + MIN_VERSION_RETRY_AFTER;
                st.next_retry_at = Some(st.next_retry_at.map_or(retry_at, |cur| cur.min(retry_at)));
                if st.active_poll.is_some() {
                    stream_to_abort = st.request_poll_restart();
                }
            } else if all_definitive {
                entry.needs_retry = false;
                let new_ver = entry
                    .refreshed_at
                    .map_or(ver_before, |prev| prev.max(ver_before));
                entry.refreshed_at = Some(new_ver);
                st.clear_retry_if_idle();
                if st.active_poll.is_some_and(|(active, _)| new_ver < active) {
                    stream_to_abort = st.request_poll_restart();
                }
            } else {
                entry.needs_retry = true;
                let first_retry = st.next_retry_at.is_none();
                let retry_at = *st
                    .next_retry_at
                    .get_or_insert_with(|| Instant::now() + DEFAULT_VERSION_RETRY_AFTER);
                if first_retry
                    && st
                        .active_poll
                        .is_some_and(|(_, poll_deadline)| poll_deadline > retry_at)
                {
                    stream_to_abort = st.request_poll_restart();
                }
            }
            shared.cv.notify_all();
        }
        (st.on_refresh.clone(), stream_to_abort)
    };
    if let Some(stream) = stream_to_abort {
        let _ = stream.shutdown(Shutdown::Both);
    }
    if let Some(cb) = cb {
        cb(service_id);
    }
}

fn service_has_ready_replica(directory: &ApiIngressDirectory, service_id: &str) -> bool {
    directory
        .get_service_pool(service_id)
        .is_some_and(|pool| pool.eligible_replica_count() > 0)
}

pub(crate) fn duration_to_ms_ceil(d: Duration) -> u64 {
    if d.is_zero() {
        0
    } else {
        d.as_nanos().div_ceil(1_000_000) as u64
    }
}

/// Build the canonical JSON body for `POST /v1/internal/ingress/wakeup` shared by
/// [`ApiReplicaWakeup::wakeup_service`] and [`crate::load_report::LoadReporter`].
pub(crate) fn build_wakeup_body(
    service_id: &str,
    timeout_ms: u64,
    queued: u64,
    in_flight: u64,
) -> String {
    let mut obj = BTreeMap::new();
    obj.insert(
        "service_id".to_owned(),
        json::JsonValue::String(service_id.to_owned()),
    );
    obj.insert(
        "timeout_ms".to_owned(),
        json::JsonValue::Number(json::JsonNumber::Uint(timeout_ms)),
    );
    obj.insert(
        "queued".to_owned(),
        json::JsonValue::Number(json::JsonNumber::Uint(queued)),
    );
    obj.insert(
        "in_flight".to_owned(),
        json::JsonValue::Number(json::JsonNumber::Uint(in_flight)),
    );
    obj.insert("wait".to_owned(), json::JsonValue::Bool(false));
    json::JsonValue::Object(obj).to_json_string()
}

pub(crate) fn parse_wakeup_response(
    resp: &HttpResponse,
    directory: &ApiIngressDirectory,
) -> Result<u64, ApiClientError> {
    if resp.status != 202 {
        if (200..300).contains(&resp.status) {
            return Err(ApiClientError::InvalidResponse(format!(
                "expected 202 Accepted from wakeup, got HTTP {}",
                resp.status
            )));
        }
        let (code, stamp) = parse_error_envelope(&resp.body)?;
        directory.observe_stamp(stamp);
        return Err(api_error(resp.status, code, stamp));
    }

    let val = json::parse_bytes(&resp.body)?;
    let map = val.as_object().ok_or_else(|| {
        ApiClientError::InvalidResponse("wakeup response is not a JSON object".into())
    })?;
    let (directory_epoch, directory_version) = required_directory_stamp(map)?;
    directory.observe_directory_version(directory_epoch, directory_version);
    Ok(directory_version)
}

/// [`ReplicaWakeup`] implementation posting non-blocking `POST /v1/internal/ingress/wakeup`
/// (`"wait": false`) and watching the paired [`DirectoryVersionWatcher`] so held requests are
/// woken as soon as a ready replica appears in the directory.
pub struct ApiReplicaWakeup {
    config: ApiClientConfig,
    client: HttpApiClient,
    directory: Arc<ApiIngressDirectory>,
    watcher: Arc<DirectoryVersionWatcher>,
}

impl ApiReplicaWakeup {
    pub fn new(config: ApiClientConfig, directory: Arc<ApiIngressDirectory>) -> Self {
        let watcher = Arc::new(DirectoryVersionWatcher::new(
            config.clone(),
            Arc::clone(&directory),
        ));
        Self::with_watcher(config, directory, watcher)
    }

    pub fn with_watcher(
        config: ApiClientConfig,
        directory: Arc<ApiIngressDirectory>,
        watcher: Arc<DirectoryVersionWatcher>,
    ) -> Self {
        let client = HttpApiClient::new(config.clone());
        Self {
            config,
            client,
            directory,
            watcher,
        }
    }

    pub fn watcher(&self) -> &Arc<DirectoryVersionWatcher> {
        &self.watcher
    }

    /// Wire the watcher's refresh callback to notify `coordinator` whenever a refreshed service
    /// has a ready replica. Holds a weak reference to avoid a coordinator -> wakeup -> watcher
    /// reference cycle.
    pub fn attach_coordinator(&self, coordinator: Arc<ScaleFromZeroCoordinator>) {
        let weak = Arc::downgrade(&coordinator);
        let dir = Arc::clone(&self.directory);
        self.watcher.set_on_refresh(Arc::new(move |service_id| {
            if service_has_ready_replica(&dir, service_id)
                && let Some(coord) = weak.upgrade()
            {
                coord.notify_replica_ready(service_id);
            }
        }));
    }

    /// Post a non-blocking `POST /v1/internal/ingress/wakeup` (`"wait": false`) for `service_id`
    /// and return the `directory_version` carried by the `202 Accepted` response.
    pub fn wakeup_service(
        &self,
        service_id: &str,
        demand: WakeDemand,
    ) -> Result<u64, ApiClientError> {
        if service_id.trim().is_empty() {
            return Err(ApiClientError::InvalidInput("empty service_id".into()));
        }
        let wait = demand.wait.min(MAX_WAKE_DEMAND_TTL);
        let timeout_ms = duration_to_ms_ceil(wait);
        let in_flight = self
            .directory
            .get_service_pool(service_id)
            .map_or(0, |pool| pool.total_in_flight());
        let body = build_wakeup_body(service_id, timeout_ms, demand.queued as u64, in_flight);

        let resp = self.client.request(
            "POST",
            INGRESS_WAKEUP_PATH,
            Some(body.as_bytes()),
            self.config.bearer_token.as_deref(),
            self.config.io_timeout,
        )?;

        parse_wakeup_response(&resp, &self.directory)
    }
}

impl ReplicaWakeup for ApiReplicaWakeup {
    fn ensure_replica(&self, service_id: &str, demand: WakeDemand) -> Result<(), WakeupError> {
        let _ = self
            .wakeup_service(service_id, demand)
            .map_err(|e| WakeupError(e.to_string()))?;

        self.watcher.watch(service_id, Instant::now() + demand.wait);
        self.watcher.refresh_service(service_id);
        Ok(())
    }
}

// ===========================================================================
// 4b. `ServiceAuthFeed`: `GET /v1/internal/ingress/service-auth` Poller (Issue 278)
// ===========================================================================

/// `GET <path>?service_id=<id>`: the API's hashed tokens and `auth_required` for one service.
pub const SERVICE_AUTH_SNAPSHOT_PATH: &str = "/v1/internal/ingress/service-auth";

/// The only `token_hash` scheme this router can check.
pub const SERVICE_TOKEN_HASH_SCHEME: &str = "rvisor-service-token-v1";

/// A snapshot whose `max_age_ms` is below this is malformed: it could never be fresh for long.
pub const MIN_SERVICE_AUTH_MAX_AGE: Duration = Duration::from_millis(200);

/// The feed never polls faster than this, whatever its config or the snapshot says.
pub const MIN_SERVICE_AUTH_POLL: Duration = Duration::from_millis(50);

/// Configuration for [`ServiceAuthFeed`].
#[derive(Clone, Debug)]
pub struct ServiceAuthFeedConfig {
    /// Sends `signer_token`, else `bearer_token` (admin or `--ingress-signer-token`).
    pub client: ApiClientConfig,
    pub service_id: String,
    /// A snapshot naming another owner is refused: this router serves one tenant.
    pub tenant_id: TenantId,
    /// Fixed refetch cadence (default 1 s), capped at half the snapshot's `max_age_ms` and
    /// floored at [`MIN_SERVICE_AUTH_POLL`].
    pub poll_interval: Duration,
}

impl ServiceAuthFeedConfig {
    pub fn new(
        client: ApiClientConfig,
        service_id: impl Into<String>,
        tenant_id: TenantId,
    ) -> Self {
        Self {
            client,
            service_id: service_id.into(),
            tenant_id,
            poll_interval: Duration::from_secs(1),
        }
    }
}

/// Fetch one snapshot. Its `fetched_at` is when this call started.
pub fn fetch_service_auth_snapshot(
    config: &ServiceAuthFeedConfig,
) -> Result<ServiceAuthSnapshot, ApiClientError> {
    let fetched_at = Instant::now();
    let client = HttpApiClient::new(config.client.clone());
    let path = format!(
        "{SERVICE_AUTH_SNAPSHOT_PATH}?service_id={}",
        percent_encode_query(&config.service_id)
    );
    let token = config
        .client
        .signer_token
        .as_deref()
        .or(config.client.bearer_token.as_deref());
    let resp = client.request("GET", &path, None, token, config.client.io_timeout)?;
    if resp.status != 200 {
        let (code, stamp) = parse_error_envelope(&resp.body)?;
        return Err(api_error(resp.status, code, stamp));
    }
    parse_service_auth_snapshot(&resp.body, config, fetched_at)
}

fn parse_service_auth_snapshot(
    body: &[u8],
    config: &ServiceAuthFeedConfig,
    fetched_at: Instant,
) -> Result<ServiceAuthSnapshot, ApiClientError> {
    let bad = |msg: &str| ApiClientError::InvalidResponse(format!("service-auth snapshot: {msg}"));
    let val = json::parse_bytes(body)?;
    let obj = val.as_object().ok_or_else(|| bad("not a JSON object"))?;
    if required_str(obj, "service_id")? != config.service_id {
        return Err(bad("names another service"));
    }
    if required_u64(obj, "tenant_id")? != config.tenant_id {
        return Err(bad("names another tenant"));
    }
    if required_str(obj, "token_hash")? != SERVICE_TOKEN_HASH_SCHEME {
        return Err(bad("unknown token_hash scheme"));
    }
    let auth_required = required_bool(obj, "auth_required")?;
    let max_age = Duration::from_millis(required_u64(obj, "max_age_ms")?);
    if max_age < MIN_SERVICE_AUTH_MAX_AGE {
        return Err(bad("max_age_ms below the router's floor"));
    }
    let entries = obj
        .get("tokens")
        .and_then(json::JsonValue::as_array)
        .ok_or_else(|| bad("missing `tokens` array"))?;
    let mut tokens = Vec::with_capacity(entries.len());
    for entry in entries {
        let e = entry
            .as_object()
            .ok_or_else(|| bad("token is not an object"))?;
        tokens.push(HashedServiceToken {
            token_id: required_str(e, "token_id")?.to_owned(),
            salt: decode_hex_array(required_str(e, "salt_hex")?)
                .ok_or_else(|| bad("salt_hex is not 32 hex digits"))?,
            hash: decode_hex_array(required_str(e, "hash_hex")?)
                .ok_or_else(|| bad("hash_hex is not 64 hex digits"))?,
        });
    }
    Ok(ServiceAuthSnapshot {
        auth_required,
        tokens,
        fetched_at,
        max_age,
    })
}

pub(crate) fn decode_hex_array<const N: usize>(hex: &str) -> Option<[u8; N]> {
    let digits = hex.as_bytes();
    if digits.len() != 2 * N {
        return None;
    }
    let nibble = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = [0u8; N];
    for (i, [hi, lo]) in digits.as_chunks::<2>().0.iter().enumerate() {
        out[i] = (nibble(*hi)? << 4) | nibble(*lo)?;
    }
    Some(out)
}

/// Background poller keeping a [`HashedServiceAuth`] fed from the API on a fixed cadence.
///
/// - A good `200` replaces the snapshot; its age counts from when its fetch started.
/// - Any other HTTP answer (`404 service_not_found`, `403`, `5xx`) or a malformed or foreign
///   snapshot clears it: deny everything until the next good fetch.
/// - A transport error keeps the last snapshot, which denies by itself once `max_age` passes.
pub struct ServiceAuthFeed {
    auth: Arc<HashedServiceAuth>,
    stop: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl ServiceAuthFeed {
    /// Start polling into a fresh [`HashedServiceAuth`] (deny-all until the first snapshot).
    pub fn start(config: ServiceAuthFeedConfig) -> io::Result<Self> {
        let auth = Arc::new(HashedServiceAuth::new());
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let auth_bg = Arc::clone(&auth);
        let thread = thread::Builder::new()
            .name(format!("rvisor-svc-auth-{}", config.service_id))
            .spawn(move || {
                loop {
                    let started = Instant::now();
                    let wait = match fetch_service_auth_snapshot(&config) {
                        Ok(snap) => {
                            let wait = config.poll_interval.min(snap.max_age / 2);
                            auth_bg.install(snap);
                            wait
                        }
                        Err(ApiClientError::Io(_)) => config.poll_interval,
                        Err(_) => {
                            auth_bg.clear();
                            config.poll_interval
                        }
                    };
                    let left = wait
                        .max(MIN_SERVICE_AUTH_POLL)
                        .saturating_sub(started.elapsed());
                    match stop_rx.recv_timeout(left) {
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        _ => return,
                    }
                }
            })?;
        Ok(Self {
            auth,
            stop: Some(stop_tx),
            thread: Some(thread),
        })
    }

    pub fn auth(&self) -> &Arc<HashedServiceAuth> {
        &self.auth
    }

    /// The router gate this feed keeps current.
    pub fn auth_config(&self) -> ServiceAuthConfig {
        ServiceAuthConfig::HashedTokens(Arc::clone(&self.auth))
    }
}

impl Drop for ServiceAuthFeed {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ===========================================================================
// 5. Dedicated-Pool Async Remote Signer (RFC 8446 §4.4.3 + Hazard B:F4.3)
// ===========================================================================

/// 64 space bytes (`0x20`) leading every TLS 1.3 `CertificateVerify` signing input (RFC 8446 §4.4.3).
pub const TLS13_CERT_VERIFY_SPACES: [u8; 64] = [0x20; 64];

/// Context string + NUL separator for TLS 1.3 server `CertificateVerify` (34 bytes).
pub const TLS13_SERVER_CERT_VERIFY_CONTEXT: &[u8; 34] = b"TLS 1.3, server CertificateVerify\0";

/// Total RFC 8446 §4.4.3 fixed prefix length (`64 + 34 = 98` bytes).
pub const TLS13_SERVER_CERT_VERIFY_PREFIX_LEN: usize = 98;

/// Expected total signing input length for SHA-256 transcript hashes (`98 + 32 = 130` bytes).
pub const TLS13_SERVER_CERT_VERIFY_SHA256_LEN: usize = 130;

/// Expected total signing input length for SHA-384 transcript hashes (`98 + 48 = 146` bytes).
pub const TLS13_SERVER_CERT_VERIFY_SHA384_LEN: usize = 146;

/// Supported remote TLS 1.3 `CertificateVerify` signature schemes.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum RemoteSignScheme {
    EcdsaP256Sha256,
    EcdsaP384Sha384,
    Ed25519,
}

impl RemoteSignScheme {
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::EcdsaP256Sha256 => "ecdsa_p256_sha256",
            Self::EcdsaP384Sha384 => "ecdsa_p384_sha384",
            Self::Ed25519 => "ed25519",
        }
    }
}

/// Request submitted to [`AsyncRemoteSignerPool::submit`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignRequest {
    pub hostname: String,
    pub tenant_id: TenantId,
    pub cert_id: u64,
    pub scheme: RemoteSignScheme,
    /// Full RFC 8446 §4.4.3 signing input: 98-byte server context prefix + 32/48-byte transcript hash.
    pub payload: Vec<u8>,
}

/// Errors returned by [`AsyncRemoteSignerPool`], [`SignTicket`], and [`RemoteSignBackend`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SignPoolError {
    /// Payload violated RFC 8446 §4.4.3 98-byte server `CertificateVerify` prefix or length rules.
    InvalidTls13ContextPrefix { reason: String },
    /// Per-tenant token-bucket rate limit exceeded (Hazard B:F4.3).
    RateLimited { tenant_id: TenantId },
    /// Dedicated signer work queue is full (bounded backpressure).
    QueueFull { max_queue_depth: usize },
    /// Signer pool has been shut down.
    PoolShutdown,
    /// Caller's `recv_timeout` elapsed before signature completed.
    Timeout,
    /// Remote signing backend returned an error or invalid response.
    BackendFailed(String),
}

impl fmt::Display for SignPoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTls13ContextPrefix { reason } => {
                write!(
                    f,
                    "invalid RFC 8446 server CertificateVerify payload: {reason}"
                )
            }
            Self::RateLimited { tenant_id } => {
                write!(
                    f,
                    "remote signer rate limit exceeded for tenant {tenant_id}"
                )
            }
            Self::QueueFull { max_queue_depth } => {
                write!(
                    f,
                    "remote signer queue full (max_queue_depth={max_queue_depth})"
                )
            }
            Self::PoolShutdown => write!(f, "remote signer pool shut down"),
            Self::Timeout => write!(f, "remote signer ticket timed out"),
            Self::BackendFailed(msg) => write!(f, "remote signer backend failed: {msg}"),
        }
    }
}

impl std::error::Error for SignPoolError {}

/// Strictly validate that `payload` is a compliant RFC 8446 §4.4.3 TLS 1.3 server
/// `CertificateVerify` signing input:
/// - Total length MUST be `130` (SHA-256 transcript hash) or `146` (SHA-384 transcript hash),
/// - Bytes `0..64` MUST all be `0x20`,
/// - Bytes `64..98` MUST equal `b"TLS 1.3, server CertificateVerify\0"`.
pub fn validate_tls13_server_cert_verify_payload(payload: &[u8]) -> Result<(), SignPoolError> {
    if payload.len() != TLS13_SERVER_CERT_VERIFY_SHA256_LEN
        && payload.len() != TLS13_SERVER_CERT_VERIFY_SHA384_LEN
    {
        return Err(SignPoolError::InvalidTls13ContextPrefix {
            reason: format!(
                "expected length 130 (SHA-256) or 146 (SHA-384), got {}",
                payload.len()
            ),
        });
    }
    if payload[..64] != TLS13_CERT_VERIFY_SPACES
        || &payload[64..TLS13_SERVER_CERT_VERIFY_PREFIX_LEN] != TLS13_SERVER_CERT_VERIFY_CONTEXT
    {
        return Err(SignPoolError::InvalidTls13ContextPrefix {
            reason: "missing RFC 8446 §4.4.3 98-byte server CertificateVerify context prefix"
                .to_owned(),
        });
    }
    Ok(())
}

/// Construct a compliant RFC 8446 §4.4.3 TLS 1.3 server `CertificateVerify` signing payload
/// from a 32-byte (SHA-256) or 48-byte (SHA-384) handshake transcript hash.
pub fn build_tls13_server_cert_verify_payload(
    transcript_hash: &[u8],
) -> Result<Vec<u8>, SignPoolError> {
    if transcript_hash.len() != 32 && transcript_hash.len() != 48 {
        return Err(SignPoolError::InvalidTls13ContextPrefix {
            reason: format!(
                "transcript hash must be 32 or 48 bytes, got {}",
                transcript_hash.len()
            ),
        });
    }
    let mut out = Vec::with_capacity(TLS13_SERVER_CERT_VERIFY_PREFIX_LEN + transcript_hash.len());
    out.extend_from_slice(&TLS13_CERT_VERIFY_SPACES);
    out.extend_from_slice(TLS13_SERVER_CERT_VERIFY_CONTEXT);
    out.extend_from_slice(transcript_hash);
    Ok(out)
}

/// Pluggable remote signing backend invoked on [`AsyncRemoteSignerPool`] worker threads.
pub trait RemoteSignBackend: Send + Sync {
    fn sign(&self, request: &SignRequest) -> Result<Vec<u8>, SignPoolError>;
}

/// HTTP/1.1 [`RemoteSignBackend`] calling `POST /v1/internal/ingress/sign`.
pub struct HttpRemoteSignBackend {
    config: ApiClientConfig,
    client: HttpApiClient,
}

impl HttpRemoteSignBackend {
    pub fn new(config: ApiClientConfig) -> Self {
        let client = HttpApiClient::new(config.clone());
        Self { config, client }
    }
}

impl RemoteSignBackend for HttpRemoteSignBackend {
    fn sign(&self, request: &SignRequest) -> Result<Vec<u8>, SignPoolError> {
        // Defense-in-depth: never transmit a non-RFC-8446 signing payload over the wire.
        validate_tls13_server_cert_verify_payload(&request.payload)?;

        let normalized_host = normalize_cache_key(&request.hostname)
            .ok_or_else(|| SignPoolError::BackendFailed("empty hostname in SignRequest".into()))?;
        let mut obj = BTreeMap::new();
        obj.insert(
            "hostname".to_owned(),
            json::JsonValue::String(normalized_host),
        );
        obj.insert(
            "tenant_id".to_owned(),
            json::JsonValue::Number(json::JsonNumber::Uint(request.tenant_id)),
        );
        obj.insert(
            "cert_id".to_owned(),
            json::JsonValue::Number(json::JsonNumber::Uint(request.cert_id)),
        );
        obj.insert(
            "scheme".to_owned(),
            json::JsonValue::String(request.scheme.as_wire_str().to_owned()),
        );
        obj.insert(
            "payload_b64".to_owned(),
            json::JsonValue::String(base64_encode(&request.payload)),
        );
        let body = json::JsonValue::Object(obj).to_json_string();
        let token = self
            .config
            .signer_token
            .as_deref()
            .or(self.config.bearer_token.as_deref());

        let resp = self
            .client
            .request(
                "POST",
                "/v1/internal/ingress/sign",
                Some(body.as_bytes()),
                token,
                self.config.io_timeout,
            )
            .map_err(|e| SignPoolError::BackendFailed(e.to_string()))?;

        if resp.status != 200 {
            let (code, _) = parse_error_envelope(&resp.body)
                .map_err(|e| SignPoolError::BackendFailed(format!("HTTP {} ({e})", resp.status)))?;
            return Err(SignPoolError::BackendFailed(format!(
                "HTTP {} ({code})",
                resp.status
            )));
        }

        let val = json::parse_bytes(&resp.body)
            .map_err(|e| SignPoolError::BackendFailed(e.to_string()))?;
        let map = val.as_object().ok_or_else(|| {
            SignPoolError::BackendFailed("sign response is not a JSON object".into())
        })?;
        let sig_b64 = required_str(map, "signature_b64")
            .map_err(|e| SignPoolError::BackendFailed(e.to_string()))?;
        let sig = base64_decode(sig_b64)
            .map_err(|e| SignPoolError::BackendFailed(format!("invalid signature_b64: {e}")))?;
        if sig.is_empty() {
            return Err(SignPoolError::BackendFailed(
                "signer returned empty signature".into(),
            ));
        }
        Ok(sig)
    }
}

/// Configuration for [`AsyncRemoteSignerPool`].
#[derive(Clone, Debug)]
pub struct AsyncRemoteSignerConfig {
    /// Dedicated worker thread count (clamped `>= 1`; default: 4).
    pub worker_threads: usize,
    /// Bounded pending queue capacity (clamped `>= 1`; default: 256).
    pub max_queue_depth: usize,
    /// Per-tenant sustained signing rate in requests/sec (`0.0` disables rate limiting; default: 100.0).
    pub per_tenant_rate_per_sec: f64,
    /// Per-tenant burst tokens allowed when `per_tenant_rate_per_sec > 0.0` (clamped `>= 1`; default: 20).
    pub per_tenant_burst: u32,
}

impl Default for AsyncRemoteSignerConfig {
    fn default() -> Self {
        Self {
            worker_threads: 4,
            max_queue_depth: 256,
            per_tenant_rate_per_sec: 100.0,
            per_tenant_burst: 20,
        }
    }
}

/// Snapshot of [`AsyncRemoteSignerPool`] operational counters.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SignPoolStats {
    pub submitted: u64,
    pub completed: u64,
    pub failed: u64,
    pub rejected_prefix: u64,
    pub rejected_rate_limited: u64,
    pub rejected_queue_full: u64,
    pub in_flight: usize,
    pub queued: usize,
}

struct TicketInner {
    state: Mutex<Option<Result<Vec<u8>, SignPoolError>>>,
    cv: Condvar,
}

impl TicketInner {
    fn new() -> Self {
        Self {
            state: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    fn complete(&self, res: Result<Vec<u8>, SignPoolError>) {
        let mut guard = self.state.lock().unwrap();
        if guard.is_none() {
            *guard = Some(res);
            self.cv.notify_all();
        }
    }
}

/// Non-blocking completion handle returned immediately by [`AsyncRemoteSignerPool::submit`].
pub struct SignTicket {
    inner: Arc<TicketInner>,
}

impl SignTicket {
    /// Return `true` if the signing operation has finished (successfully or with an error).
    pub fn is_ready(&self) -> bool {
        self.inner.state.lock().unwrap().is_some()
    }

    /// Non-blocking poll for completion.
    ///
    /// Returns `None` while the signing request is still queued or running on a worker thread,
    /// and `Some(result)` once completed (consuming the result).
    pub fn try_recv(&self) -> Option<Result<Vec<u8>, SignPoolError>> {
        self.inner.state.lock().unwrap().take()
    }

    /// Wait up to `timeout` for completion without busy-spinning.
    ///
    /// Returns [`SignPoolError::Timeout`] if still pending when `timeout` expires (the ticket
    /// remains valid and can be polled again).
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Vec<u8>, SignPoolError> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.inner.state.lock().unwrap();
        loop {
            if let Some(res) = guard.take() {
                return res;
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(SignPoolError::Timeout);
            }
            let wait_for = deadline.saturating_duration_since(now);
            let (next, _) = self.inner.cv.wait_timeout(guard, wait_for).unwrap();
            guard = next;
        }
    }

    /// Block until the signing operation completes or the pool shuts down.
    pub fn recv(&self) -> Result<Vec<u8>, SignPoolError> {
        let mut guard = self.inner.state.lock().unwrap();
        loop {
            if let Some(res) = guard.take() {
                return res;
            }
            guard = self.inner.cv.wait(guard).unwrap();
        }
    }
}

struct TenantBucket {
    tokens: f64,
    last_refill: Instant,
}

struct SignJob {
    request: SignRequest,
    ticket: Arc<TicketInner>,
}

struct PoolSharedState {
    queue: VecDeque<SignJob>,
    buckets: HashMap<TenantId, TenantBucket>,
    shutdown: bool,
    stats: SignPoolStats,
}

struct PoolCore {
    max_queue_depth: usize,
    per_tenant_rate_per_sec: f64,
    per_tenant_burst: f64,
    state: Mutex<PoolSharedState>,
    cv: Condvar,
}

/// Dedicated bounded worker-thread remote signing pool that keeps proxy reactor threads
/// strictly non-blocking during TLS 1.3 `CertificateVerify` remote signing RPCs.
pub struct AsyncRemoteSignerPool {
    core: Arc<PoolCore>,
    workers: Vec<JoinHandle<()>>,
}

impl AsyncRemoteSignerPool {
    /// Start an [`AsyncRemoteSignerPool`] backed by `backend`.
    pub fn start(
        config: AsyncRemoteSignerConfig,
        backend: Arc<dyn RemoteSignBackend>,
    ) -> io::Result<Self> {
        let worker_count = config.worker_threads.max(1);
        let max_queue_depth = config.max_queue_depth.max(1);
        let rate =
            if config.per_tenant_rate_per_sec.is_finite() && config.per_tenant_rate_per_sec > 0.0 {
                config.per_tenant_rate_per_sec
            } else {
                0.0
            };
        let burst = f64::from(config.per_tenant_burst.max(1));

        let core = Arc::new(PoolCore {
            max_queue_depth,
            per_tenant_rate_per_sec: rate,
            per_tenant_burst: burst,
            state: Mutex::new(PoolSharedState {
                queue: VecDeque::with_capacity(max_queue_depth.min(1024)),
                buckets: HashMap::new(),
                shutdown: false,
                stats: SignPoolStats::default(),
            }),
            cv: Condvar::new(),
        });

        let mut workers = Vec::with_capacity(worker_count);
        for idx in 0..worker_count {
            let core_bg = Arc::clone(&core);
            let backend_bg = Arc::clone(&backend);
            match thread::Builder::new()
                .name(format!("rvisor-remote-signer-{idx}"))
                .spawn(move || signer_worker_loop(&core_bg, backend_bg.as_ref()))
            {
                Ok(h) => workers.push(h),
                Err(e) => {
                    // Clean up already-spawned workers before returning error.
                    {
                        let mut st = core.state.lock().unwrap();
                        st.shutdown = true;
                        core.cv.notify_all();
                    }
                    for h in workers {
                        let _ = h.join();
                    }
                    return Err(e);
                }
            }
        }

        Ok(Self { core, workers })
    }

    /// Non-blocking submission of a TLS 1.3 `CertificateVerify` signing request.
    ///
    /// Enforces in order:
    /// 1. Strict RFC 8446 §4.4.3 98-byte server `CertificateVerify` prefix + length (`130` or `146`).
    /// 2. Per-tenant token-bucket rate limit (Hazard B:F4.3).
    /// 3. Bounded queue depth (`max_queue_depth`).
    pub fn submit(&self, request: SignRequest) -> Result<SignTicket, SignPoolError> {
        if let Err(err) = validate_tls13_server_cert_verify_payload(&request.payload) {
            self.core.state.lock().unwrap().stats.rejected_prefix += 1;
            return Err(err);
        }

        let now = Instant::now();
        let mut st = self.core.state.lock().unwrap();
        if st.shutdown {
            return Err(SignPoolError::PoolShutdown);
        }

        // 1. Check per-tenant token bucket without consuming a token yet so QueueFull never
        //    burns a tenant's rate-limit budget.
        if self.core.per_tenant_rate_per_sec > 0.0 {
            let bucket = st
                .buckets
                .entry(request.tenant_id)
                .or_insert_with(|| TenantBucket {
                    tokens: self.core.per_tenant_burst,
                    last_refill: now,
                });
            let elapsed = now
                .saturating_duration_since(bucket.last_refill)
                .as_secs_f64();
            bucket.tokens = (bucket.tokens + elapsed * self.core.per_tenant_rate_per_sec)
                .min(self.core.per_tenant_burst);
            bucket.last_refill = now;
            if bucket.tokens < 1.0 {
                st.stats.rejected_rate_limited += 1;
                return Err(SignPoolError::RateLimited {
                    tenant_id: request.tenant_id,
                });
            }
        }

        // 2. Enforce bounded queue depth.
        if st.queue.len() >= self.core.max_queue_depth {
            st.stats.rejected_queue_full += 1;
            return Err(SignPoolError::QueueFull {
                max_queue_depth: self.core.max_queue_depth,
            });
        }

        // 3. Deduct token and enqueue job.
        if self.core.per_tenant_rate_per_sec > 0.0
            && let Some(bucket) = st.buckets.get_mut(&request.tenant_id)
        {
            bucket.tokens = (bucket.tokens - 1.0).max(0.0);
        }

        let ticket_inner = Arc::new(TicketInner::new());
        st.queue.push_back(SignJob {
            request,
            ticket: Arc::clone(&ticket_inner),
        });
        st.stats.submitted += 1;
        st.stats.queued = st.queue.len();
        self.core.cv.notify_one();

        Ok(SignTicket {
            inner: ticket_inner,
        })
    }

    /// Snapshot current pool statistics.
    pub fn stats(&self) -> SignPoolStats {
        self.core.state.lock().unwrap().stats
    }

    /// Gracefully shut down the worker pool, failing any unstarted queued tickets with
    /// [`SignPoolError::PoolShutdown`] and joining every worker thread.
    pub fn shutdown(&mut self) {
        let abandoned: Vec<SignJob> = {
            let mut st = self.core.state.lock().unwrap();
            st.shutdown = true;
            let drained: Vec<SignJob> = st.queue.drain(..).collect();
            st.stats.queued = 0;
            self.core.cv.notify_all();
            drained
        };
        for job in abandoned {
            job.ticket.complete(Err(SignPoolError::PoolShutdown));
        }
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for AsyncRemoteSignerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn signer_worker_loop(core: &PoolCore, backend: &dyn RemoteSignBackend) {
    loop {
        let job = {
            let mut st = core.state.lock().unwrap();
            loop {
                if let Some(job) = st.queue.pop_front() {
                    st.stats.queued = st.queue.len();
                    st.stats.in_flight += 1;
                    break job;
                }
                if st.shutdown {
                    return;
                }
                st = core.cv.wait(st).unwrap();
            }
        };

        let result = backend.sign(&job.request);
        {
            let mut st = core.state.lock().unwrap();
            st.stats.in_flight = st.stats.in_flight.saturating_sub(1);
            match &result {
                Ok(_) => st.stats.completed += 1,
                Err(_) => st.stats.failed += 1,
            }
        }
        job.ticket.complete(result);
    }
}

// ===========================================================================
// 6. `HttpCertFetchClient`: Internal Certificate Material Fetch
// ===========================================================================

/// Certificate chain + private key returned by `POST /v1/internal/ingress/certs/fetch`.
///
/// The private key bytes are strictly redacted in [`fmt::Debug`].
#[derive(Clone, Eq, PartialEq)]
pub struct FetchedCertMaterial {
    pub hostname: String,
    pub tenant_id: TenantId,
    pub cert_id: u64,
    pub cert_chain_pem: String,
    private_key_bytes: Vec<u8>,
}

impl FetchedCertMaterial {
    /// Access the raw decoded private key bytes (e.g., PKCS#8 DER).
    pub fn private_key_bytes(&self) -> &[u8] {
        &self.private_key_bytes
    }

    /// Consume and return the raw decoded private key bytes.
    pub fn into_private_key_bytes(self) -> Vec<u8> {
        self.private_key_bytes
    }
}

impl fmt::Debug for FetchedCertMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FetchedCertMaterial")
            .field("hostname", &self.hostname)
            .field("tenant_id", &self.tenant_id)
            .field("cert_id", &self.cert_id)
            .field("cert_chain_pem_len", &self.cert_chain_pem.len())
            .field(
                "private_key",
                &format!("[REDACTED; {} bytes]", self.private_key_bytes.len()),
            )
            .finish()
    }
}

/// HTTP/1.1 client for `POST /v1/internal/ingress/certs/fetch`.
pub struct HttpCertFetchClient {
    config: ApiClientConfig,
    client: HttpApiClient,
}

impl HttpCertFetchClient {
    pub fn new(config: ApiClientConfig) -> Self {
        let client = HttpApiClient::new(config.clone());
        Self { config, client }
    }

    /// Fetch certificate chain PEM and private key material for `(hostname, tenant_id, cert_id)`.
    pub fn fetch_cert(
        &self,
        hostname: &str,
        tenant_id: TenantId,
        cert_id: u64,
    ) -> Result<FetchedCertMaterial, ApiClientError> {
        let normalized_host = normalize_cache_key(hostname)
            .ok_or_else(|| ApiClientError::InvalidInput("empty hostname".into()))?;
        let mut obj = BTreeMap::new();
        obj.insert(
            "hostname".to_owned(),
            json::JsonValue::String(normalized_host.clone()),
        );
        obj.insert(
            "tenant_id".to_owned(),
            json::JsonValue::Number(json::JsonNumber::Uint(tenant_id)),
        );
        obj.insert(
            "cert_id".to_owned(),
            json::JsonValue::Number(json::JsonNumber::Uint(cert_id)),
        );
        let body = json::JsonValue::Object(obj).to_json_string();
        let token = self
            .config
            .signer_token
            .as_deref()
            .or(self.config.bearer_token.as_deref());

        let resp = self.client.request(
            "POST",
            "/v1/internal/ingress/certs/fetch",
            Some(body.as_bytes()),
            token,
            self.config.io_timeout,
        )?;

        if resp.status != 200 {
            let (code, stamp) = parse_error_envelope(&resp.body)?;
            return Err(api_error(resp.status, code, stamp));
        }

        let val = json::parse_bytes(&resp.body)?;
        let map = val.as_object().ok_or_else(|| {
            ApiClientError::InvalidResponse("cert fetch response is not a JSON object".into())
        })?;
        let cert_chain_pem = required_str(map, "cert_chain_pem")?.to_owned();
        if cert_chain_pem.is_empty() {
            return Err(ApiClientError::InvalidResponse(
                "cert fetch `cert_chain_pem` is empty".into(),
            ));
        }
        let priv_b64 = required_str(map, "private_key_b64")?;
        let private_key_bytes = base64_decode(priv_b64)?;
        if private_key_bytes.is_empty() {
            return Err(ApiClientError::InvalidResponse(
                "cert fetch `private_key_b64` decoded empty".into(),
            ));
        }

        let resp_hostname = optional_str(map, "hostname")?
            .and_then(normalize_cache_key)
            .unwrap_or(normalized_host);
        let resp_tenant_id = optional_u64(map, "tenant_id")?.unwrap_or(tenant_id);
        let resp_cert_id = optional_u64(map, "cert_id")?.unwrap_or(cert_id);

        Ok(FetchedCertMaterial {
            hostname: resp_hostname,
            tenant_id: resp_tenant_id,
            cert_id: resp_cert_id,
            cert_chain_pem,
            private_key_bytes,
        })
    }
}

// ===========================================================================
// 7. Wire JSON Parsers & Helpers
// ===========================================================================

fn normalize_cache_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

fn api_error(status: u16, code: String, stamp: Option<(u64, u64)>) -> ApiClientError {
    ApiClientError::ApiError {
        status,
        code,
        directory_epoch: stamp.map(|(e, _)| e),
        directory_version: stamp.map(|(_, v)| v),
    }
}

fn parse_directory_epoch(raw: &str) -> Result<u64, ApiClientError> {
    (raw.len() == 16 && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| u64::from_str_radix(raw, 16).ok())
        .flatten()
        .ok_or_else(|| {
            ApiClientError::InvalidResponse(format!(
                "invalid `directory_epoch` `{raw}`: expected 16 lower-case hex digits"
            ))
        })
}

fn required_directory_stamp(
    obj: &BTreeMap<String, json::JsonValue>,
) -> Result<(u64, u64), ApiClientError> {
    let version = required_u64(obj, "directory_version")?;
    let epoch = parse_directory_epoch(required_str(obj, "directory_epoch")?)?;
    Ok((epoch, version))
}

fn optional_directory_stamp(
    obj: &BTreeMap<String, json::JsonValue>,
) -> Result<Option<(u64, u64)>, ApiClientError> {
    if !obj.contains_key("directory_version") {
        return Ok(None);
    }
    required_directory_stamp(obj).map(Some)
}

fn parse_error_envelope(body: &[u8]) -> Result<(String, Option<(u64, u64)>), ApiClientError> {
    if let Ok(val) = json::parse_bytes(body)
        && let Some(obj) = val.as_object()
    {
        let code = obj
            .get("error")
            .and_then(json::JsonValue::as_str)
            .unwrap_or("unknown_error")
            .to_owned();
        let stamp = optional_directory_stamp(obj)?;
        return Ok((code, stamp));
    }
    Ok(("unknown_error".to_owned(), None))
}

fn parse_ingress_lookup(
    body: &[u8],
    default_staleness_ms: u64,
    default_drain_timeout_ms: u64,
    data_prefix_48: [u8; 6],
) -> Result<ApiIngressLookup, ApiClientError> {
    let val = json::parse_bytes(body)?;
    let obj = val.as_object().ok_or_else(|| {
        ApiClientError::InvalidResponse("ingress lookup response is not a JSON object".into())
    })?;

    let routable = required_bool(obj, "routable")?;
    let hostname = required_str(obj, "hostname")?.to_ascii_lowercase();
    let (directory_epoch, directory_version) = required_directory_stamp(obj)?;
    let tenant_id = required_u64(obj, "tenant_id")?;

    let domain_kind = match required_str(obj, "domain_kind")? {
        "platform_wildcard" => ApiDomainKind::PlatformWildcard,
        "custom" => ApiDomainKind::Custom,
        other => {
            return Err(ApiClientError::InvalidResponse(format!(
                "unknown domain_kind `{other}`"
            )));
        }
    };

    let exposure_mode = match required_str(obj, "exposure_mode")? {
        "shared_proxy" => ExposureMode::SharedProxy,
        "public_ipv6" => ExposureMode::PublicIpv6,
        "dedicated_url" => ExposureMode::DedicatedUrl,
        other => {
            return Err(ApiClientError::InvalidResponse(format!(
                "unknown exposure_mode `{other}`"
            )));
        }
    };

    let cert_id = optional_u64(obj, "cert_id")?;
    let cert_tenant_id = optional_u64(obj, "cert_tenant_id")?;

    let ownership_state = match required_str(obj, "ownership_state")? {
        "platform_wildcard" => ApiOwnershipState::PlatformWildcard,
        "verified" => ApiOwnershipState::Verified,
        "pending_ownership" | "pending" | "unverified" => ApiOwnershipState::PendingOwnership,
        "revoked" => ApiOwnershipState::Revoked,
        other => {
            return Err(ApiClientError::InvalidResponse(format!(
                "unknown ownership_state `{other}`"
            )));
        }
    };

    let target_obj = obj
        .get("target")
        .and_then(json::JsonValue::as_object)
        .ok_or_else(|| {
            ApiClientError::InvalidResponse("missing or non-object `target` field".into())
        })?;

    let target = match required_str(target_obj, "kind")? {
        "single_job" => {
            let job_id = parse_job_id(required_str(target_obj, "job_id")?)?;
            let port_u64 = required_u64(target_obj, "port")?;
            let port = u16::try_from(port_u64).map_err(|_| {
                ApiClientError::InvalidResponse(format!("single_job port out of range: {port_u64}"))
            })?;
            let tls_mode = match required_str(target_obj, "tls_mode")? {
                "terminate" => ApiTlsMode::Terminate,
                "passthrough" => ApiTlsMode::Passthrough,
                other => {
                    return Err(ApiClientError::InvalidResponse(format!(
                        "unknown tls_mode `{other}`"
                    )));
                }
            };
            let endpoint = match optional_str(target_obj, "endpoint")? {
                Some(ep) => Some(ep.parse::<SocketAddr>().map_err(|e| {
                    ApiClientError::InvalidResponse(format!(
                        "invalid single_job endpoint `{ep}`: {e}"
                    ))
                })?),
                None => None,
            };
            ApiIngressTarget::SingleJob(ApiSingleJobTarget {
                job_id,
                port,
                tls_mode,
                endpoint,
            })
        }
        "replica_pool" => {
            let service_id = required_str(target_obj, "service_id")?.to_owned();
            let pool_tenant_id = optional_u64(target_obj, "tenant_id")?.unwrap_or(tenant_id);
            let balancing_policy = parse_balancing_policy(
                target_obj.get("balancing_policy").ok_or_else(|| {
                    ApiClientError::InvalidResponse("missing `balancing_policy` field".into())
                })?,
                default_staleness_ms,
            )?;
            let scale_from_zero = optional_bool(target_obj, "scale_from_zero")?.unwrap_or(false);
            let drain_timeout_ms =
                optional_u64(target_obj, "drain_timeout_ms")?.unwrap_or(default_drain_timeout_ms);
            let hold_timeout_ms = match optional_u64(target_obj, "hold_timeout_ms")? {
                Some(0) => {
                    return Err(ApiClientError::InvalidResponse(
                        "field `hold_timeout_ms` must be positive".into(),
                    ));
                }
                other => other,
            };
            let max_held = match optional_u64(target_obj, "max_held")? {
                Some(0) => {
                    return Err(ApiClientError::InvalidResponse(
                        "field `max_held` must be positive".into(),
                    ));
                }
                Some(v) => Some(u32::try_from(v).map_err(|_| {
                    ApiClientError::InvalidResponse(format!("max_held out of u32 range: {v}"))
                })?),
                None => None,
            };

            let replicas_arr = target_obj
                .get("replicas")
                .and_then(json::JsonValue::as_array)
                .ok_or_else(|| {
                    ApiClientError::InvalidResponse("missing or non-array `replicas` field".into())
                })?;
            let mut replicas = Vec::with_capacity(replicas_arr.len());
            for item in replicas_arr {
                let r_obj = item.as_object().ok_or_else(|| {
                    ApiClientError::InvalidResponse("replica entry is not a JSON object".into())
                })?;
                let job_id = parse_job_id(required_str(r_obj, "job_id")?)?;
                let endpoint = parse_replica_endpoint(r_obj, job_id, data_prefix_48)?;
                let state = match required_str(r_obj, "state")? {
                    "ready" | "healthy" => ApiReplicaState::Healthy,
                    "draining" => ApiReplicaState::Draining,
                    "unhealthy" => ApiReplicaState::Unhealthy,
                    other => {
                        return Err(ApiClientError::InvalidResponse(format!(
                            "unknown replica state `{other}`"
                        )));
                    }
                };
                let reported_load_score = match optional_u64(r_obj, "reported_load_score")? {
                    Some(v) => Some(u32::try_from(v).map_err(|_| {
                        ApiClientError::InvalidResponse(format!(
                            "reported_load_score out of u32 range: {v}"
                        ))
                    })?),
                    None => None,
                };
                replicas.push(ApiReplicaEntry {
                    job_id,
                    endpoint,
                    state,
                    reported_load_score,
                });
            }

            ApiIngressTarget::ReplicaPool(ApiReplicaPoolTarget {
                service_id,
                tenant_id: pool_tenant_id,
                balancing_policy,
                scale_from_zero,
                drain_timeout_ms,
                hold_timeout_ms,
                max_held,
                replicas,
            })
        }
        other => {
            return Err(ApiClientError::InvalidResponse(format!(
                "unknown target kind `{other}`"
            )));
        }
    };

    Ok(ApiIngressLookup {
        routable,
        hostname,
        directory_epoch,
        directory_version,
        tenant_id,
        domain_kind,
        exposure_mode,
        cert_id,
        cert_tenant_id,
        ownership_state,
        target,
    })
}

fn parse_location(job_id: JobId, body: &[u8]) -> Result<SandboxLocation, ApiClientError> {
    let value = json::parse_bytes(body)?;
    let obj = value.as_object().ok_or_else(|| {
        ApiClientError::InvalidResponse("location response must be an object".into())
    })?;
    let worker_addr = required_str(obj, "tunnel_addr")?
        .parse::<SocketAddr>()
        .ok()
        .filter(|addr| !addr.ip().is_unspecified() && addr.port() != 0)
        .ok_or_else(|| ApiClientError::InvalidResponse("invalid tunnel_addr".into()))?;
    Ok(SandboxLocation {
        job_id,
        worker_addr,
        worker_id: required_u64(obj, "worker_id")?,
        region_id: u16::try_from(required_u64(obj, "region_id")?)
            .map_err(|_| ApiClientError::InvalidResponse("region_id exceeds u16".into()))?,
        epoch: rvisor_protocol::PlacementEpoch(required_u64(obj, "epoch")?),
        network_id: required_u64(obj, "network_id")?,
    })
}

fn parse_replica_endpoint(
    r_obj: &BTreeMap<String, json::JsonValue>,
    job_id: JobId,
    data_prefix_48: [u8; 6],
) -> Result<SocketAddr, ApiClientError> {
    let endpoint_opt = optional_str(r_obj, "endpoint")?;
    let port_opt = optional_u64(r_obj, "port")?;
    match (endpoint_opt, port_opt) {
        (Some(endpoint_str), None) => endpoint_str.parse::<SocketAddr>().map_err(|e| {
            ApiClientError::InvalidResponse(format!(
                "invalid replica endpoint `{endpoint_str}`: {e}"
            ))
        }),
        (None, Some(port_u64)) => {
            let port = u16::try_from(port_u64)
                .ok()
                .filter(|&p| p != 0)
                .ok_or_else(|| {
                    ApiClientError::InvalidResponse(format!(
                        "replica port out of range (expected 1..=65535): {port_u64}"
                    ))
                })?;
            Ok(SocketAddr::from((
                derive_sandbox_ipv6(data_prefix_48, job_id),
                port,
            )))
        }
        (Some(_), Some(_)) => Err(ApiClientError::InvalidResponse(
            "replica entry must specify only one of `endpoint` or `port`, not both".into(),
        )),
        (None, None) => Err(ApiClientError::InvalidResponse(
            "replica entry must specify exactly one of `endpoint` or `port`".into(),
        )),
    }
}

fn parse_balancing_policy(
    val: &json::JsonValue,
    default_staleness_ms: u64,
) -> Result<BalancingPolicy, ApiClientError> {
    if let Some(shorthand) = val.as_str() {
        return match shorthand {
            "round_robin" => Ok(BalancingPolicy::RoundRobin),
            "least_in_flight" => Ok(BalancingPolicy::LeastInFlight),
            "bounded_consistent_hash" => Ok(BalancingPolicy::BoundedConsistentHash {
                key_source: HashKeySource::ClientAddr,
                load_bound_pct: 125,
            }),
            "least_loaded_reported" => Ok(BalancingPolicy::LeastLoadedReported {
                max_staleness_ms: default_staleness_ms,
            }),
            other => Err(ApiClientError::InvalidResponse(format!(
                "unknown balancing_policy `{other}`"
            ))),
        };
    }

    let obj = val.as_object().ok_or_else(|| {
        ApiClientError::InvalidResponse("`balancing_policy` must be an object or string".into())
    })?;
    match required_str(obj, "kind")? {
        "round_robin" => Ok(BalancingPolicy::RoundRobin),
        "least_in_flight" => Ok(BalancingPolicy::LeastInFlight),
        "bounded_consistent_hash" => {
            let key_source = match optional_str(obj, "key")? {
                None | Some("default") | Some("client_addr") | Some("client_ip") => {
                    HashKeySource::ClientAddr
                }
                Some("header") => {
                    let name = optional_str(obj, "header_name")?
                        .or(optional_str(obj, "key_name")?)
                        .or(optional_str(obj, "name")?)
                        .unwrap_or("x-routing-key");
                    HashKeySource::Header(name.to_owned())
                }
                Some("cookie") => {
                    let name = optional_str(obj, "cookie_name")?
                        .or(optional_str(obj, "key_name")?)
                        .or(optional_str(obj, "name")?)
                        .unwrap_or("rvisor_affinity");
                    HashKeySource::Cookie(name.to_owned())
                }
                Some(raw) if raw.starts_with("header:") => {
                    HashKeySource::Header(raw["header:".len()..].to_owned())
                }
                Some(raw) if raw.starts_with("cookie:") => {
                    HashKeySource::Cookie(raw["cookie:".len()..].to_owned())
                }
                Some(other) => {
                    return Err(ApiClientError::InvalidResponse(format!(
                        "unknown bounded_consistent_hash key `{other}`"
                    )));
                }
            };
            let load_bound_raw = optional_u64(obj, "load_bound")?
                .or(optional_u64(obj, "load_bound_pct")?)
                .unwrap_or(125);
            let load_bound_pct = u32::try_from(load_bound_raw)
                .map_err(|_| {
                    ApiClientError::InvalidResponse(format!(
                        "load_bound out of u32 range: {load_bound_raw}"
                    ))
                })?
                .max(100);
            Ok(BalancingPolicy::BoundedConsistentHash {
                key_source,
                load_bound_pct,
            })
        }
        "least_loaded_reported" => {
            let max_staleness_ms =
                optional_u64(obj, "max_staleness_ms")?.unwrap_or(default_staleness_ms);
            Ok(BalancingPolicy::LeastLoadedReported { max_staleness_ms })
        }
        other => Err(ApiClientError::InvalidResponse(format!(
            "unknown balancing_policy.kind `{other}`"
        ))),
    }
}

/// Parse a job id from an API response, with the codec's refusal as
/// [`ApiClientError::InvalidResponse`].
pub fn parse_job_id(raw: &str) -> Result<JobId, ApiClientError> {
    raw.parse::<JobId>()
        .map_err(|err| ApiClientError::InvalidResponse(format!("invalid job_id: {err}")))
}

fn required_str<'a>(
    obj: &'a BTreeMap<String, json::JsonValue>,
    key: &str,
) -> Result<&'a str, ApiClientError> {
    obj.get(key)
        .and_then(json::JsonValue::as_str)
        .ok_or_else(|| ApiClientError::InvalidResponse(format!("missing string field `{key}`")))
}

fn optional_str<'a>(
    obj: &'a BTreeMap<String, json::JsonValue>,
    key: &str,
) -> Result<Option<&'a str>, ApiClientError> {
    match obj.get(key) {
        None | Some(json::JsonValue::Null) => Ok(None),
        Some(json::JsonValue::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(ApiClientError::InvalidResponse(format!(
            "field `{key}` must be a string or null"
        ))),
    }
}

fn required_bool(
    obj: &BTreeMap<String, json::JsonValue>,
    key: &str,
) -> Result<bool, ApiClientError> {
    obj.get(key)
        .and_then(json::JsonValue::as_bool)
        .ok_or_else(|| ApiClientError::InvalidResponse(format!("missing bool field `{key}`")))
}

fn optional_bool(
    obj: &BTreeMap<String, json::JsonValue>,
    key: &str,
) -> Result<Option<bool>, ApiClientError> {
    match obj.get(key) {
        None | Some(json::JsonValue::Null) => Ok(None),
        Some(json::JsonValue::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(ApiClientError::InvalidResponse(format!(
            "field `{key}` must be a bool or null"
        ))),
    }
}

fn required_u64(obj: &BTreeMap<String, json::JsonValue>, key: &str) -> Result<u64, ApiClientError> {
    obj.get(key)
        .and_then(json::JsonValue::as_u64)
        .ok_or_else(|| ApiClientError::InvalidResponse(format!("missing u64 field `{key}`")))
}

fn optional_u64(
    obj: &BTreeMap<String, json::JsonValue>,
    key: &str,
) -> Result<Option<u64>, ApiClientError> {
    match obj.get(key) {
        None | Some(json::JsonValue::Null) => Ok(None),
        Some(v) => v.as_u64().map(Some).ok_or_else(|| {
            ApiClientError::InvalidResponse(format!("field `{key}` must be a u64 or null"))
        }),
    }
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

// ===========================================================================
// 8. Pure-Std HTTP/1.1 Transport
// ===========================================================================

pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) body: Vec<u8>,
    retry_after_secs: Option<u64>,
}

pub(crate) struct HttpApiClient {
    config: ApiClientConfig,
}

impl HttpApiClient {
    pub(crate) fn new(config: ApiClientConfig) -> Self {
        Self { config }
    }

    pub(crate) fn fetch_location(
        &self,
        job_id: JobId,
        register_stream: impl FnOnce(&TcpStream) -> bool,
    ) -> Result<Option<SandboxLocation>, ApiClientError> {
        let resp = self.request_abortable(
            "GET",
            &format!("/v1/internal/locations/{job_id}"),
            None,
            self.config
                .bearer_token
                .as_deref()
                .or(self.config.signer_token.as_deref()),
            self.config.io_timeout,
            register_stream,
            || (),
        )?;
        match resp.status {
            200 => parse_location(job_id, &resp.body).map(Some),
            404 => Ok(None),
            status => Err(api_error(status, "location_lookup".into(), None)),
        }
    }

    fn build_request_head(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&[u8]>,
        auth_token: Option<&str>,
    ) -> Result<String, ApiClientError> {
        if path_and_query
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            return Err(ApiClientError::InvalidInput(
                "request path contains CR/LF/NUL".into(),
            ));
        }
        if let Some(tok) = auth_token
            && tok.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            return Err(ApiClientError::InvalidInput(
                "authorization token contains CR/LF/NUL".into(),
            ));
        }

        let mut req_head = String::with_capacity(256);
        let _ = write!(
            req_head,
            "{method} {path_and_query} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n",
            self.config.base_addr
        );
        if let Some(tok) = auth_token {
            let _ = write!(req_head, "Authorization: Bearer {tok}\r\n");
        }
        if let Some(b) = body {
            let _ = write!(
                req_head,
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                b.len()
            );
        }
        req_head.push_str("\r\n");
        Ok(req_head)
    }

    fn request(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&[u8]>,
        auth_token: Option<&str>,
        io_timeout: Duration,
    ) -> Result<HttpResponse, ApiClientError> {
        let req_head = self.build_request_head(method, path_and_query, body, auth_token)?;

        if let Some(mtls) = &self.config.svid_mtls {
            let (mut tls_stream, _peer_svid) = mtls
                .connect(
                    self.config.base_addr,
                    self.config.connect_timeout,
                    io_timeout,
                )
                .map_err(|e| {
                    ApiClientError::Io(format!("mTLS connect {}: {e}", self.config.base_addr))
                })?;
            write_http_request(&mut tls_stream, &req_head, body)?;
            read_http_response(&mut tls_stream)
        } else {
            let mut stream =
                TcpStream::connect_timeout(&self.config.base_addr, self.config.connect_timeout)
                    .map_err(|e| {
                        ApiClientError::Io(format!("connect {}: {e}", self.config.base_addr))
                    })?;
            let _ = stream.set_nodelay(true);
            stream
                .set_read_timeout(Some(io_timeout))
                .map_err(|e| ApiClientError::Io(format!("set_read_timeout: {e}")))?;
            stream
                .set_write_timeout(Some(io_timeout))
                .map_err(|e| ApiClientError::Io(format!("set_write_timeout: {e}")))?;
            write_http_request(&mut stream, &req_head, body)?;
            read_http_response(&mut stream)
        }
    }

    fn request_cancellable(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&[u8]>,
        auth_token: Option<&str>,
        io_timeout: Duration,
        shared: &WatcherShared,
    ) -> Option<HttpResponse> {
        let req_head = self
            .build_request_head(method, path_and_query, body, auth_token)
            .ok()?;
        {
            let st = shared.state.lock().unwrap();
            if st.stopped || st.restart_poll {
                return None;
            }
        }

        let mut stream =
            TcpStream::connect_timeout(&self.config.base_addr, self.config.connect_timeout).ok()?;
        let _ = stream.set_nodelay(true);
        stream.set_read_timeout(Some(io_timeout)).ok()?;
        stream.set_write_timeout(Some(io_timeout)).ok()?;

        {
            let mut st = shared.state.lock().unwrap();
            if st.stopped || st.restart_poll {
                let _ = stream.shutdown(Shutdown::Both);
                return None;
            }
            st.active_stream = stream.try_clone().ok();
        }

        if let Some(mtls) = &self.config.svid_mtls {
            let (mut tls_stream, _peer_svid) = mtls.wrap_stream(stream).ok()?;
            write_http_request(&mut tls_stream, &req_head, body).ok()?;
            read_http_response(&mut tls_stream).ok()
        } else {
            write_http_request(&mut stream, &req_head, body).ok()?;
            read_http_response(&mut stream).ok()
        }
    }

    /// Execute one HTTP request, letting `register_stream` record a clone of the live socket so
    /// shutdown can abort it immediately; `clear_stream` always runs on return.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request_abortable(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&[u8]>,
        auth_token: Option<&str>,
        io_timeout: Duration,
        register_stream: impl FnOnce(&TcpStream) -> bool,
        clear_stream: impl FnOnce(),
    ) -> Result<HttpResponse, ApiClientError> {
        let req_head = self.build_request_head(method, path_and_query, body, auth_token)?;

        let mut stream =
            TcpStream::connect_timeout(&self.config.base_addr, self.config.connect_timeout)
                .map_err(|e| {
                    ApiClientError::Io(format!("connect {}: {e}", self.config.base_addr))
                })?;
        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(io_timeout))
            .map_err(|e| ApiClientError::Io(format!("set_read_timeout: {e}")))?;
        stream
            .set_write_timeout(Some(io_timeout))
            .map_err(|e| ApiClientError::Io(format!("set_write_timeout: {e}")))?;

        if !register_stream(&stream) {
            let _ = stream.shutdown(Shutdown::Both);
            return Err(ApiClientError::Io("request aborted".into()));
        }
        struct ClearGuard<F: FnOnce()>(Option<F>);
        impl<F: FnOnce()> Drop for ClearGuard<F> {
            fn drop(&mut self) {
                if let Some(f) = self.0.take() {
                    f();
                }
            }
        }
        let _clear = ClearGuard(Some(clear_stream));

        if let Some(mtls) = &self.config.svid_mtls {
            let (mut tls_stream, _peer_svid) = mtls.wrap_stream(stream).map_err(|e| {
                ApiClientError::Io(format!("mTLS handshake {}: {e}", self.config.base_addr))
            })?;
            write_http_request(&mut tls_stream, &req_head, body)?;
            read_http_response(&mut tls_stream)
        } else {
            write_http_request(&mut stream, &req_head, body)?;
            read_http_response(&mut stream)
        }
    }
}

fn write_http_request<W: Write>(
    stream: &mut W,
    req_head: &str,
    body: Option<&[u8]>,
) -> Result<(), ApiClientError> {
    stream
        .write_all(req_head.as_bytes())
        .map_err(|e| ApiClientError::Io(format!("write request headers: {e}")))?;
    if let Some(b) = body {
        stream
            .write_all(b)
            .map_err(|e| ApiClientError::Io(format!("write request body: {e}")))?;
    }
    stream
        .flush()
        .map_err(|e| ApiClientError::Io(format!("flush request: {e}")))?;
    Ok(())
}

fn read_http_response<R: Read>(stream: &mut R) -> Result<HttpResponse, ApiClientError> {
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];

    // 1. Read until `\r\n\r\n` header terminator.
    let header_end = loop {
        if let Some(pos) = find_crlfcrlf(&raw) {
            break pos;
        }
        if raw.len() >= MAX_HTTP_HEADER_BYTES {
            return Err(ApiClientError::InvalidResponse(
                "HTTP response headers exceed limit".into(),
            ));
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                return Err(ApiClientError::InvalidResponse(
                    "unexpected EOF while reading HTTP response headers".into(),
                ));
            }
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(ApiClientError::Io(format!("read response headers: {e}"))),
        }
    };

    let header_text = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| ApiClientError::InvalidResponse("non-UTF-8 HTTP response headers".into()))?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| ApiClientError::InvalidResponse("missing HTTP status line".into()))?;
    let status = parse_http_status_line(status_line)?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut retry_after_secs: Option<u64> = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(ApiClientError::InvalidResponse(format!(
                "malformed HTTP response header line `{line}`"
            )));
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            let parsed = value.parse::<usize>().map_err(|_| {
                ApiClientError::InvalidResponse(format!("invalid Content-Length `{value}`"))
            })?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(ApiClientError::InvalidResponse(
                    "conflicting Content-Length headers".into(),
                ));
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && value
                .split(',')
                .any(|t| t.trim().eq_ignore_ascii_case("chunked"))
        {
            is_chunked = true;
        } else if name.eq_ignore_ascii_case("retry-after")
            && let Ok(secs) = value.parse::<u64>()
        {
            retry_after_secs = Some(secs);
        }
    }

    let mut tail = raw[header_end + 4..].to_vec();

    let body = if is_chunked {
        decode_chunked_body(stream, &mut tail)?
    } else if let Some(expected) = content_length {
        if expected > MAX_HTTP_BODY_BYTES {
            return Err(ApiClientError::InvalidResponse(format!(
                "response Content-Length {expected} exceeds max {MAX_HTTP_BODY_BYTES}"
            )));
        }
        if tail.len() > expected {
            tail.truncate(expected);
        } else {
            tail.reserve(expected - tail.len());
            while tail.len() < expected {
                let remaining = expected - tail.len();
                let to_read = remaining.min(chunk.len());
                match stream.read(&mut chunk[..to_read]) {
                    Ok(0) => {
                        return Err(ApiClientError::InvalidResponse(format!(
                            "unexpected EOF reading body (got {} of {expected} bytes)",
                            tail.len()
                        )));
                    }
                    Ok(n) => tail.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(ApiClientError::Io(format!("read response body: {e}"))),
                }
            }
        }
        tail
    } else {
        // Read to EOF (safe because we always send `Connection: close`).
        loop {
            if tail.len() > MAX_HTTP_BODY_BYTES {
                return Err(ApiClientError::InvalidResponse(
                    "response body exceeded maximum size".into(),
                ));
            }
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if tail.len() + n > MAX_HTTP_BODY_BYTES {
                        return Err(ApiClientError::InvalidResponse(
                            "response body exceeded maximum size".into(),
                        ));
                    }
                    tail.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(ApiClientError::Io(format!("read response body: {e}"))),
            }
        }
        tail
    };

    Ok(HttpResponse {
        status,
        body,
        retry_after_secs,
    })
}

fn find_crlfcrlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_http_status_line(line: &str) -> Result<u16, ApiClientError> {
    let mut parts = line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| ApiClientError::InvalidResponse("empty HTTP status line".into()))?;
    if !version.starts_with("HTTP/1.") {
        return Err(ApiClientError::InvalidResponse(format!(
            "unsupported HTTP version `{version}`"
        )));
    }
    let code_str = parts
        .next()
        .ok_or_else(|| ApiClientError::InvalidResponse("missing HTTP status code".into()))?;
    let code: u16 = code_str.parse().map_err(|_| {
        ApiClientError::InvalidResponse(format!("invalid HTTP status code `{code_str}`"))
    })?;
    if !(100..=599).contains(&code) {
        return Err(ApiClientError::InvalidResponse(format!(
            "HTTP status code out of range: {code}"
        )));
    }
    Ok(code)
}

fn decode_chunked_body<R: Read>(
    stream: &mut R,
    buf: &mut Vec<u8>,
) -> Result<Vec<u8>, ApiClientError> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    let mut tmp = [0u8; 4096];

    let mut fill_until = |stream: &mut R,
                          buf: &mut Vec<u8>,
                          cursor: usize,
                          needed_end: usize|
     -> Result<(), ApiClientError> {
        while buf.len() < needed_end {
            match stream.read(&mut tmp) {
                Ok(0) => {
                    return Err(ApiClientError::InvalidResponse(
                        "unexpected EOF in chunked HTTP body".into(),
                    ));
                }
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.len().saturating_sub(cursor) > MAX_HTTP_BODY_BYTES + 64 * 1024 {
                        return Err(ApiClientError::InvalidResponse(
                            "chunked response exceeded limit".into(),
                        ));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(ApiClientError::Io(format!("read chunked body: {e}"))),
            }
        }
        Ok(())
    };

    loop {
        // Find `\r\n` ending chunk size line.
        let line_end = loop {
            if let Some(rel) = buf[cursor..].windows(2).position(|w| w == b"\r\n") {
                break cursor + rel;
            }
            fill_until(stream, buf, cursor, buf.len() + 1)?;
        };
        let size_line = std::str::from_utf8(&buf[cursor..line_end])
            .map_err(|_| ApiClientError::InvalidResponse("non-UTF-8 chunk size line".into()))?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_part, 16).map_err(|_| {
            ApiClientError::InvalidResponse(format!("invalid chunk size `{hex_part}`"))
        })?;
        cursor = line_end + 2;

        if chunk_len == 0 {
            // Consume optional trailers ending with `\r\n`.
            break;
        }
        if out.len().saturating_add(chunk_len) > MAX_HTTP_BODY_BYTES {
            return Err(ApiClientError::InvalidResponse(
                "decoded chunked body exceeds max size".into(),
            ));
        }

        let chunk_end = cursor + chunk_len;
        fill_until(stream, buf, cursor, chunk_end + 2)?;
        if &buf[chunk_end..chunk_end + 2] != b"\r\n" {
            return Err(ApiClientError::InvalidResponse(
                "missing CRLF after chunk payload".into(),
            ));
        }
        out.extend_from_slice(&buf[cursor..chunk_end]);
        cursor = chunk_end + 2;

        // Compact already-consumed prefix periodically.
        if cursor > 8192 {
            buf.drain(..cursor);
            cursor = 0;
        }
    }

    Ok(out)
}

fn percent_encode_query(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

// ===========================================================================
// 9. Strict Pure-Std RFC 4648 Base64 Codec
// ===========================================================================

const B64_ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode `input` into standard RFC 4648 padded Base64.
pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(B64_ENC[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_ENC[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ENC[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ENC[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Strictly decode standard RFC 4648 padded Base64.
pub fn base64_decode(input: &str) -> Result<Vec<u8>, ApiClientError> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err(ApiClientError::InvalidResponse(
            "base64 length is not a multiple of 4".into(),
        ));
    }

    let decode_val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a' + 26)),
            b'0'..=b'9' => Some(u32::from(b - b'0' + 52)),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };

    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let (chunks, _) = bytes.as_chunks::<4>();
    let num_chunks = chunks.len();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == num_chunks;
        let v0 = decode_val(chunk[0])
            .ok_or_else(|| ApiClientError::InvalidResponse("invalid base64 character".into()))?;
        let v1 = decode_val(chunk[1])
            .ok_or_else(|| ApiClientError::InvalidResponse("invalid base64 character".into()))?;

        match (chunk[2], chunk[3]) {
            (b'=', b'=') if is_last => {
                if (v1 & 0x0f) != 0 {
                    return Err(ApiClientError::InvalidResponse(
                        "non-canonical base64 padding bits".into(),
                    ));
                }
                out.push(((v0 << 2) | (v1 >> 4)) as u8);
            }
            (c2, b'=') if is_last => {
                let v2 = decode_val(c2).ok_or_else(|| {
                    ApiClientError::InvalidResponse("invalid base64 character".into())
                })?;
                if (v2 & 0x03) != 0 {
                    return Err(ApiClientError::InvalidResponse(
                        "non-canonical base64 padding bits".into(),
                    ));
                }
                out.push(((v0 << 2) | (v1 >> 4)) as u8);
                out.push((((v1 & 0x0f) << 4) | (v2 >> 2)) as u8);
            }
            (c2, c3) => {
                let v2 = decode_val(c2).ok_or_else(|| {
                    ApiClientError::InvalidResponse("invalid base64 character".into())
                })?;
                let v3 = decode_val(c3).ok_or_else(|| {
                    ApiClientError::InvalidResponse("invalid base64 character".into())
                })?;
                out.push(((v0 << 2) | (v1 >> 4)) as u8);
                out.push((((v1 & 0x0f) << 4) | (v2 >> 2)) as u8);
                out.push((((v2 & 0x03) << 6) | v3) as u8);
            }
        }
    }

    Ok(out)
}

// ===========================================================================
// 10. Strict Pure-Std RFC 8259 JSON Parser & Serializer
// ===========================================================================

pub(crate) mod json {
    use std::collections::BTreeMap;
    use std::fmt::Write as _;

    use super::ApiClientError;

    const MAX_DEPTH: usize = 64;

    #[derive(Clone, Debug, PartialEq)]
    pub(crate) enum JsonNumber {
        Uint(u64),
        Int(i64),
        /// Any other literal, an integer outside both ranges included; infinite beyond `f64`.
        Float(f64),
    }

    impl JsonNumber {
        pub(crate) fn as_u64(&self) -> Option<u64> {
            match *self {
                Self::Uint(v) => Some(v),
                Self::Int(v) => u64::try_from(v).ok(),
                Self::Float(_) => None,
            }
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(crate) enum JsonValue {
        Null,
        Bool(bool),
        Number(JsonNumber),
        String(String),
        Array(Vec<JsonValue>),
        Object(BTreeMap<String, JsonValue>),
    }

    impl JsonValue {
        pub(crate) fn as_bool(&self) -> Option<bool> {
            match *self {
                Self::Bool(b) => Some(b),
                _ => None,
            }
        }

        pub(crate) fn as_u64(&self) -> Option<u64> {
            match self {
                Self::Number(n) => n.as_u64(),
                _ => None,
            }
        }

        pub(crate) fn as_str(&self) -> Option<&str> {
            match self {
                Self::String(s) => Some(s.as_str()),
                _ => None,
            }
        }

        pub(crate) fn as_array(&self) -> Option<&[JsonValue]> {
            match self {
                Self::Array(arr) => Some(arr.as_slice()),
                _ => None,
            }
        }

        pub(crate) fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
            match self {
                Self::Object(obj) => Some(obj),
                _ => None,
            }
        }

        pub(crate) fn to_json_string(&self) -> String {
            let mut out = String::new();
            write_value(self, &mut out);
            out
        }
    }

    pub(crate) fn parse_bytes(bytes: &[u8]) -> Result<JsonValue, ApiClientError> {
        let text = std::str::from_utf8(bytes).map_err(|_| {
            ApiClientError::InvalidResponse("JSON payload is not valid UTF-8".into())
        })?;
        let mut parser = Parser {
            bytes: text.as_bytes(),
            pos: 0,
        };
        parser.skip_ws();
        let val = parser.parse_value(0)?;
        parser.skip_ws();
        if parser.pos != parser.bytes.len() {
            return Err(ApiClientError::InvalidResponse(format!(
                "trailing bytes after JSON value at byte {}",
                parser.pos
            )));
        }
        Ok(val)
    }

    struct Parser<'a> {
        bytes: &'a [u8],
        pos: usize,
    }

    impl<'a> Parser<'a> {
        fn err(&self, msg: impl Into<String>) -> ApiClientError {
            ApiClientError::InvalidResponse(format!(
                "JSON error at byte {}: {}",
                self.pos,
                msg.into()
            ))
        }

        fn peek(&self) -> Option<u8> {
            self.bytes.get(self.pos).copied()
        }

        fn skip_ws(&mut self) {
            while let Some(b) = self.peek() {
                if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                    self.pos += 1;
                } else {
                    break;
                }
            }
        }

        fn parse_value(&mut self, depth: usize) -> Result<JsonValue, ApiClientError> {
            if depth > MAX_DEPTH {
                return Err(self.err("JSON nesting depth exceeded"));
            }
            self.skip_ws();
            let Some(b) = self.peek() else {
                return Err(self.err("unexpected end of JSON input"));
            };
            match b {
                b'n' => {
                    self.expect_bytes(b"null")?;
                    Ok(JsonValue::Null)
                }
                b't' => {
                    self.expect_bytes(b"true")?;
                    Ok(JsonValue::Bool(true))
                }
                b'f' => {
                    self.expect_bytes(b"false")?;
                    Ok(JsonValue::Bool(false))
                }
                b'"' => self.parse_string().map(JsonValue::String),
                b'[' => self.parse_array(depth + 1),
                b'{' => self.parse_object(depth + 1),
                b'-' | b'0'..=b'9' => self.parse_number().map(JsonValue::Number),
                _ => Err(self.err(format!("unexpected byte 0x{b:02x}"))),
            }
        }

        fn expect_bytes(&mut self, expected: &[u8]) -> Result<(), ApiClientError> {
            if self.bytes.get(self.pos..self.pos + expected.len()) == Some(expected) {
                self.pos += expected.len();
                Ok(())
            } else {
                Err(self.err("unexpected literal token"))
            }
        }

        fn parse_array(&mut self, depth: usize) -> Result<JsonValue, ApiClientError> {
            self.pos += 1; // '['
            self.skip_ws();
            let mut items = Vec::new();
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(JsonValue::Array(items));
            }
            loop {
                items.push(self.parse_value(depth)?);
                self.skip_ws();
                match self.peek() {
                    Some(b',') => {
                        self.pos += 1;
                    }
                    Some(b']') => {
                        self.pos += 1;
                        return Ok(JsonValue::Array(items));
                    }
                    _ => return Err(self.err("expected `,` or `]` in array")),
                }
            }
        }

        fn parse_object(&mut self, depth: usize) -> Result<JsonValue, ApiClientError> {
            self.pos += 1; // '{'
            self.skip_ws();
            let mut map = BTreeMap::new();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(JsonValue::Object(map));
            }
            loop {
                self.skip_ws();
                if self.peek() != Some(b'"') {
                    return Err(self.err("expected string key in object"));
                }
                let key = self.parse_string()?;
                self.skip_ws();
                if self.peek() != Some(b':') {
                    return Err(self.err("expected `:` after object key"));
                }
                self.pos += 1;
                let value = self.parse_value(depth)?;
                map.insert(key, value);
                self.skip_ws();
                match self.peek() {
                    Some(b',') => {
                        self.pos += 1;
                    }
                    Some(b'}') => {
                        self.pos += 1;
                        return Ok(JsonValue::Object(map));
                    }
                    _ => return Err(self.err("expected `,` or `}` in object")),
                }
            }
        }

        fn parse_string(&mut self) -> Result<String, ApiClientError> {
            self.pos += 1; // opening '"'
            let mut out = String::new();
            while let Some(b) = self.peek() {
                match b {
                    b'"' => {
                        self.pos += 1;
                        return Ok(out);
                    }
                    b'\\' => {
                        self.pos += 1;
                        let Some(esc) = self.peek() else {
                            return Err(self.err("unterminated string escape"));
                        };
                        self.pos += 1;
                        match esc {
                            b'"' => out.push('"'),
                            b'\\' => out.push('\\'),
                            b'/' => out.push('/'),
                            b'b' => out.push('\u{0008}'),
                            b'f' => out.push('\u{000C}'),
                            b'n' => out.push('\n'),
                            b'r' => out.push('\r'),
                            b't' => out.push('\t'),
                            b'u' => {
                                let code_unit = self.parse_hex4()?;
                                if (0xD800..=0xDBFF).contains(&code_unit) {
                                    // High surrogate must be followed by \uXXXX low surrogate.
                                    self.expect_bytes(b"\\u")?;
                                    let low = self.parse_hex4()?;
                                    if !(0xDC00..=0xDFFF).contains(&low) {
                                        return Err(self.err("invalid UTF-16 low surrogate"));
                                    }
                                    let scalar = 0x10000
                                        + ((u32::from(code_unit - 0xD800)) << 10)
                                        + u32::from(low - 0xDC00);
                                    let ch = char::from_u32(scalar)
                                        .ok_or_else(|| self.err("invalid Unicode scalar"))?;
                                    out.push(ch);
                                } else if (0xDC00..=0xDFFF).contains(&code_unit) {
                                    return Err(self.err("unpaired UTF-16 low surrogate"));
                                } else {
                                    let ch = char::from_u32(u32::from(code_unit))
                                        .ok_or_else(|| self.err("invalid Unicode scalar"))?;
                                    out.push(ch);
                                }
                            }
                            _ => return Err(self.err("invalid escape sequence in JSON string")),
                        }
                    }
                    0x00..=0x1F => {
                        return Err(self.err("unescaped control character in JSON string"));
                    }
                    _ => {
                        // Copy valid UTF-8 chunk directly up to next quote, backslash, or control char.
                        let start = self.pos;
                        while let Some(c) = self.peek() {
                            if c == b'"' || c == b'\\' || c < 0x20 {
                                break;
                            }
                            self.pos += 1;
                        }
                        let s = std::str::from_utf8(&self.bytes[start..self.pos])
                            .map_err(|_| self.err("invalid UTF-8 slice in JSON string"))?;
                        out.push_str(s);
                    }
                }
            }
            Err(self.err("unterminated JSON string"))
        }

        fn parse_hex4(&mut self) -> Result<u16, ApiClientError> {
            let slice = self
                .bytes
                .get(self.pos..self.pos + 4)
                .ok_or_else(|| self.err("truncated \\uXXXX escape"))?;
            if !slice.iter().all(u8::is_ascii_hexdigit) {
                return Err(self.err("invalid hex in \\uXXXX escape"));
            }
            let hex =
                std::str::from_utf8(slice).map_err(|_| self.err("non-ASCII \\uXXXX escape"))?;
            let v = u16::from_str_radix(hex, 16)
                .map_err(|_| self.err("invalid hex in \\uXXXX escape"))?;
            self.pos += 4;
            Ok(v)
        }

        fn parse_number(&mut self) -> Result<JsonNumber, ApiClientError> {
            let start = self.pos;
            let negative = if self.peek() == Some(b'-') {
                self.pos += 1;
                true
            } else {
                false
            };

            match self.peek() {
                Some(b'0') => {
                    self.pos += 1;
                    if self.peek().is_some_and(|b| b.is_ascii_digit()) {
                        return Err(self.err("leading zeros not allowed in JSON numbers"));
                    }
                }
                Some(b'1'..=b'9') => {
                    self.pos += 1;
                    while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                        self.pos += 1;
                    }
                }
                _ => return Err(self.err("invalid JSON number")),
            }

            let mut is_float = false;
            if self.peek() == Some(b'.') {
                is_float = true;
                self.pos += 1;
                if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    return Err(self.err("missing fractional digits in JSON number"));
                }
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            if matches!(self.peek(), Some(b'e' | b'E')) {
                is_float = true;
                self.pos += 1;
                if matches!(self.peek(), Some(b'+' | b'-')) {
                    self.pos += 1;
                }
                if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    return Err(self.err("missing exponent digits in JSON number"));
                }
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
            }

            let raw = std::str::from_utf8(&self.bytes[start..self.pos])
                .map_err(|_| self.err("invalid UTF-8 in number"))?;
            // Range is the accessor's business, so a number no caller reads cannot fail a body.
            let exact = if is_float {
                None
            } else if negative {
                raw.parse().ok().map(JsonNumber::Int)
            } else {
                raw.parse().ok().map(JsonNumber::Uint)
            };
            match exact {
                Some(number) => Ok(number),
                None => raw
                    .parse()
                    .map(JsonNumber::Float)
                    .map_err(|_| self.err("invalid float")),
            }
        }
    }

    fn write_value(val: &JsonValue, out: &mut String) {
        match val {
            JsonValue::Null => out.push_str("null"),
            JsonValue::Bool(true) => out.push_str("true"),
            JsonValue::Bool(false) => out.push_str("false"),
            JsonValue::Number(JsonNumber::Uint(u)) => {
                let _ = write!(out, "{u}");
            }
            JsonValue::Number(JsonNumber::Int(i)) => {
                let _ = write!(out, "{i}");
            }
            JsonValue::Number(JsonNumber::Float(f)) => {
                let _ = write!(out, "{f}");
            }
            JsonValue::String(s) => write_escaped_str(s, out),
            JsonValue::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_value(item, out);
                }
                out.push(']');
            }
            JsonValue::Object(map) => {
                out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_escaped_str(k, out);
                    out.push(':');
                    write_value(v, out);
                }
                out.push('}');
            }
        }
    }

    fn write_escaped_str(s: &str, out: &mut String) {
        out.push('"');
        for ch in s.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\u{0008}' => out.push_str("\\b"),
                '\u{000C}' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => {
                    let _ = write!(out, "\\u{:04x}", c as u32);
                }
                c => out.push(c),
            }
        }
        out.push('"');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location_body(change: &str, replacement: Option<&str>) -> String {
        let fields = [
            ("worker_id", "18446744073709551615"),
            ("tunnel_addr", r#""10.0.0.7:7000""#),
            ("region_id", "65535"),
            ("epoch", "18446744073709551615"),
            ("network_id", "18446744073709551615"),
        ];
        let fields = fields
            .into_iter()
            .filter_map(|(name, original)| {
                let value = if name == change {
                    replacement?
                } else {
                    original
                };
                Some(format!(r#""{name}":{value}"#))
            })
            .collect::<Vec<_>>()
            .join(",");
        format!("{{{fields}}}")
    }

    #[test]
    fn location_requires_each_field_with_its_wire_type_and_range() {
        let id = JobId::new(3, 4);
        for key in [
            "worker_id",
            "region_id",
            "epoch",
            "network_id",
            "tunnel_addr",
        ] {
            for bad in [None, Some("null"), Some("false")] {
                assert!(
                    parse_location(id, location_body(key, bad).as_bytes()).is_err(),
                    "{key}: {bad:?}"
                );
            }
        }
        for key in ["worker_id", "region_id", "epoch", "network_id"] {
            for bad in [
                r#""42""#,
                "-1",
                "1.5",
                "1e1",
                "18446744073709551616",
                "1e999",
            ] {
                assert!(
                    parse_location(id, location_body(key, Some(bad)).as_bytes()).is_err(),
                    "{key}: {bad}"
                );
            }
        }
        assert!(parse_location(id, location_body("region_id", Some("65536")).as_bytes()).is_err());
        let loc = parse_location(id, location_body("", None).as_bytes()).unwrap();
        assert_eq!(loc.worker_id, u64::MAX);
        assert_eq!(loc.region_id, u16::MAX);
        assert_eq!(loc.epoch.0, u64::MAX);
        assert_eq!(loc.network_id, u64::MAX);
    }

    #[test]
    fn location_requires_a_concrete_socket_address() {
        let id = JobId::new(3, 4);
        for (address, valid) in [
            ("10.0.0.7:7000", true),
            ("[2001:db8::7]:65535", true),
            ("0.0.0.0:1", false),
            ("[::]:7", false),
            ("[::1]:0", false),
            ("10.0.0.1:0", false),
            ("10.0.0.1:65536", false),
            ("10.0.0.1", false),
            ("2001:db8::1:80", false),
            ("example.org:7000", false),
        ] {
            let body = location_body("tunnel_addr", Some(&format!(r#""{address}""#)));
            assert_eq!(
                parse_location(id, body.as_bytes()).is_ok(),
                valid,
                "{address}"
            );
        }
    }

    #[test]
    fn location_ignores_unused_fields_and_uses_the_requested_id() {
        let id = JobId::new(3, 4);
        let base = location_body("", None);
        let loc = parse_location(id, base.as_bytes()).unwrap();
        let extra = r#""job_id":18446744073709551616,"mesh_ids":{"x":[1,2,3,4,5]},"tenant_id":"100","environment_id":null,"extra":[1.5,-9223372036854775809,1e999,-1e999]"#;
        let body = format!("{},{extra}}}", base.trim_end_matches('}'));
        assert_eq!(parse_location(id, body.as_bytes()).unwrap(), loc);
        assert_eq!(loc.job_id, id);
    }

    #[test]
    fn location_rejects_non_objects_and_unreadable_json() {
        for body in [
            b"null".as_slice(),
            b"42",
            br#""location""#,
            b"[]",
            b"true",
            b"{",
            &[0xff],
        ] {
            assert!(parse_location(JobId::new(3, 4), body).is_err());
        }
        let base = location_body("", None);
        for unread in [r#""\u+041""#, r#""\u00g1""#, "01", "1e", "+1", "nul"] {
            let body = format!(r#"{},"unread":{unread}}}"#, base.trim_end_matches('}'));
            assert!(
                parse_location(JobId::new(3, 4), body.as_bytes()).is_err(),
                "{unread}"
            );
        }
    }

    #[test]
    fn error_envelope_is_read_beside_a_number_out_of_range() {
        let stamped = br#"{"error":"domain_revoked","extra":1e400,"directory_version":7,"directory_epoch":"0123456789abcdef"}"#;
        assert_eq!(
            parse_error_envelope(stamped).unwrap(),
            (
                "domain_revoked".to_owned(),
                Some((0x0123_4567_89ab_cdef, 7))
            )
        );
        assert_eq!(
            parse_error_envelope(br#"{"error":1e400}"#).unwrap(),
            ("unknown_error".to_owned(), None)
        );
        let bad_stamp =
            br#"{"error":"x","directory_version":1e400,"directory_epoch":"0123456789abcdef"}"#;
        assert!(parse_error_envelope(bad_stamp).is_err());
    }

    #[test]
    fn base64_rfc4648_vectors_and_strict_rejection() {
        let vectors: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
        ];
        for &(raw, enc) in vectors {
            assert_eq!(base64_encode(raw), enc);
            assert_eq!(base64_decode(enc).unwrap(), raw);
        }

        let all_bytes: Vec<u8> = (0u8..=255u8).collect();
        let encoded = base64_encode(&all_bytes);
        assert_eq!(base64_decode(&encoded).unwrap(), all_bytes);

        // Strict rejections: unpadded, invalid character, non-canonical trailing bits.
        assert!(base64_decode("Zm8").is_err());
        assert!(base64_decode("Zm9$").is_err());
        assert!(base64_decode("Zh==").is_err()); // non-zero low 4 bits before ==
    }

    #[test]
    fn json_roundtrip_and_strict_validation() {
        let raw = br#"{"u":18446744073709551615,"neg":-42,"ok":true,"nil":null,"arr":[1,"a\nb\u0041\ud83d\ude00"]}"#;
        let val = json::parse_bytes(raw).unwrap();
        let obj = val.as_object().unwrap();
        assert_eq!(obj.get("u").unwrap().as_u64(), Some(u64::MAX));
        assert_eq!(obj.get("ok").unwrap().as_bool(), Some(true));
        let arr = obj.get("arr").unwrap().as_array().unwrap();
        assert_eq!(arr[1].as_str(), Some("a\nbA\u{1F600}"));

        // Trailing garbage, leading zeros, and unescaped controls must fail.
        assert!(json::parse_bytes(br#"{"a":1} extra"#).is_err());
        assert!(json::parse_bytes(br#"{"a":01}"#).is_err());
        assert!(json::parse_bytes(b"\"raw\nnewline\"").is_err());
    }

    #[test]
    fn rfc8446_server_cert_verify_prefix_validation() {
        let sha256_payload = build_tls13_server_cert_verify_payload(&[0xaa; 32]).unwrap();
        assert_eq!(sha256_payload.len(), 130);
        assert!(validate_tls13_server_cert_verify_payload(&sha256_payload).is_ok());

        let sha384_payload = build_tls13_server_cert_verify_payload(&[0xbb; 48]).unwrap();
        assert_eq!(sha384_payload.len(), 146);
        assert!(validate_tls13_server_cert_verify_payload(&sha384_payload).is_ok());

        // Reject wrong length.
        assert!(build_tls13_server_cert_verify_payload(&[0xaa; 16]).is_err());
        assert!(validate_tls13_server_cert_verify_payload(&sha256_payload[..129]).is_err());

        // Reject mutated space prefix.
        let mut bad_space = sha256_payload.clone();
        bad_space[63] = b'!';
        assert!(validate_tls13_server_cert_verify_payload(&bad_space).is_err());

        // Reject client context string instead of server context string.
        let mut client_ctx = Vec::with_capacity(130);
        client_ctx.extend_from_slice(&[0x20; 64]);
        client_ctx.extend_from_slice(b"TLS 1.3, client CertificateVerify\0");
        client_ctx.extend_from_slice(&[0xcc; 32]);
        assert!(validate_tls13_server_cert_verify_payload(&client_ctx).is_err());

        // Reject missing NUL separator byte.
        let mut bad_nul = sha256_payload.clone();
        bad_nul[97] = b' ';
        assert!(validate_tls13_server_cert_verify_payload(&bad_nul).is_err());
    }

    #[test]
    fn job_id_parsing_and_debug_redaction() {
        assert_eq!(
            parse_job_id("job-000g00000000001a").unwrap(),
            JobId::new(1, 42)
        );
        assert_eq!(
            parse_job_id("job-zzzg000000000000").unwrap(),
            JobId::new(65535, 0)
        );
        assert!(parse_job_id("1").is_err());
        assert!(matches!(
            parse_job_id("1:42"),
            Err(ApiClientError::InvalidResponse(msg)) if msg.starts_with("invalid job_id: ")
        ));

        let cfg = ApiClientConfig::new("127.0.0.1:8080".parse().unwrap())
            .with_bearer_token("super-secret-bearer")
            .with_signer_token("super-secret-signer");
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-bearer"));
        assert!(!dbg.contains("super-secret-signer"));
        assert!(dbg.contains("REDACTED"));

        let cert = FetchedCertMaterial {
            hostname: "app.example.com".into(),
            tenant_id: 7,
            cert_id: 3,
            cert_chain_pem: "-----BEGIN CERTIFICATE-----\n...\n-----END CERTIFICATE-----".into(),
            private_key_bytes: b"TOP_SECRET_PRIVATE_KEY_DER_BYTES".to_vec(),
        };
        let cert_dbg = format!("{cert:?}");
        assert!(!cert_dbg.contains("TOP_SECRET_PRIVATE_KEY"));
        assert!(cert_dbg.contains("REDACTED"));
    }

    const TEST_EPOCH_HEX: &str = "0123456789abcdef";
    const TEST_EPOCH: u64 = 0x0123_4567_89ab_cdef;
    const TEST_EPOCH_2: u64 = 0xfedc_ba98_7654_3210;

    #[test]
    fn parses_single_job_without_network_id() {
        let body = br#"{
            "routable": true,
            "hostname": "job.apps.rvisor.local",
            "directory_epoch": "0123456789abcdef",
            "directory_version": 7,
            "tenant_id": 42,
            "domain_kind": "platform_wildcard",
            "exposure_mode": "shared_proxy",
            "ownership_state": "platform_wildcard",
            "target": {
                "kind": "single_job",
                "job_id": "job-000g00000000000a",
                "port": 8080,
                "tls_mode": "terminate"
            }
        }"#;
        let parsed = parse_ingress_lookup(body, 30_000, 30_000, DEFAULT_DATA_PREFIX_48).unwrap();
        assert_eq!(
            parsed.target,
            ApiIngressTarget::SingleJob(ApiSingleJobTarget {
                job_id: JobId::new(1, 10),
                port: 8080,
                tls_mode: ApiTlsMode::Terminate,
                endpoint: None,
            })
        );
    }

    #[test]
    fn parses_rvisor_infra_api_routes_m5_replica_ready_payload() {
        let body = br#"{
            "routable": true,
            "hostname": "svc.apps.rvisor.local",
            "directory_epoch": "0123456789abcdef",
            "directory_version": 7,
            "tenant_id": 42,
            "domain_kind": "platform_wildcard",
            "exposure_mode": "shared_proxy",
            "cert_id": 1,
            "cert_tenant_id": 0,
            "ownership_state": "platform_wildcard",
            "target": {
                "kind": "replica_pool",
                "service_id": "svc-42",
                "tenant_id": 42,
                "network_id": 42,
                "balancing_policy": {
                    "kind": "bounded_consistent_hash",
                    "key": "client_ip",
                    "load_bound": 125
                },
                "scale_from_zero": true,
                "drain_timeout_ms": 5000,
                "replicas": [
                    {
                        "job_id": "job-000g00000000000a",
                        "endpoint": "127.0.0.1:8080",
                        "state": "ready",
                        "reported_load_score": 150
                    },
                    {
                        "job_id": "job-000g00000000000b",
                        "endpoint": "127.0.0.1:8081",
                        "state": "draining",
                        "reported_load_score": 900
                    }
                ]
            }
        }"#;
        let parsed = parse_ingress_lookup(body, 30_000, 30_000, DEFAULT_DATA_PREFIX_48).unwrap();
        assert!(parsed.routable);
        assert_eq!(parsed.directory_epoch, TEST_EPOCH);
        assert_eq!(parsed.directory_version, 7);
        match parsed.target {
            ApiIngressTarget::ReplicaPool(pool) => {
                assert_eq!(pool.replicas.len(), 2);
                assert_eq!(pool.replicas[0].state, ApiReplicaState::Healthy);
                assert_eq!(pool.replicas[0].reported_load_score, Some(150));
                assert_eq!(pool.replicas[1].state, ApiReplicaState::Draining);
            }
            other => panic!("expected replica_pool, got {other:?}"),
        }
    }

    #[test]
    fn parses_rvisor_infra_api_bounded_consistent_hash_default_key() {
        let body = br#"{
            "routable": true,
            "hostname": "bch.apps.rvisor.local",
            "directory_epoch": "0123456789abcdef",
            "directory_version": 8,
            "tenant_id": 10,
            "domain_kind": "platform_wildcard",
            "exposure_mode": "shared_proxy",
            "cert_id": 1,
            "cert_tenant_id": 0,
            "ownership_state": "platform_wildcard",
            "target": {
                "kind": "replica_pool",
                "service_id": "svc-bch",
                "tenant_id": 10,
                "balancing_policy": {
                    "kind": "bounded_consistent_hash",
                    "key": "default",
                    "load_bound": 125
                },
                "scale_from_zero": false,
                "drain_timeout_ms": 10000,
                "replicas": []
            }
        }"#;
        let parsed = parse_ingress_lookup(body, 30_000, 30_000, DEFAULT_DATA_PREFIX_48).unwrap();
        match parsed.target {
            ApiIngressTarget::ReplicaPool(pool) => {
                assert_eq!(
                    pool.balancing_policy,
                    BalancingPolicy::BoundedConsistentHash {
                        key_source: HashKeySource::ClientAddr,
                        load_bound_pct: 125,
                    }
                );
            }
            other => panic!("expected replica_pool, got {other:?}"),
        }
    }

    fn feed_cfg() -> ServiceAuthFeedConfig {
        ServiceAuthFeedConfig::new(
            ApiClientConfig::new("127.0.0.1:9".parse().unwrap()),
            "web",
            10,
        )
    }

    #[test]
    fn parses_issue_278_service_auth_snapshot_and_refuses_foreign_ones() {
        let salt = "00112233445566778899aabbccddeeff";
        let hash = "ab".repeat(32);
        let body = |svc: &str, tenant: u64, scheme: &str, salt: &str| {
            format!(
                r#"{{"auth_mode":"bearer_token","auth_required":true,"directory_version":41,"max_age_ms":5000,"service_id":"{svc}","tenant_id":{tenant},"token_hash":"{scheme}","token_version":7,"tokens":[{{"hash_hex":"{hash}","salt_hex":"{salt}","token_id":"0123456789abcdef01234567"}}]}}"#
            )
        };
        let t0 = Instant::now();
        let snap = parse_service_auth_snapshot(
            body("web", 10, SERVICE_TOKEN_HASH_SCHEME, salt).as_bytes(),
            &feed_cfg(),
            t0,
        )
        .expect("parse snapshot");
        assert!(snap.auth_required);
        assert_eq!(snap.max_age, Duration::from_millis(5000));
        assert_eq!(snap.fetched_at, t0);
        assert_eq!(snap.tokens.len(), 1);
        assert_eq!(snap.tokens[0].token_id, "0123456789abcdef01234567");
        assert_eq!(snap.tokens[0].salt[1], 0x11);
        assert_eq!(snap.tokens[0].hash, [0xab; 32]);

        for bad in [
            body("other", 10, SERVICE_TOKEN_HASH_SCHEME, salt),
            body("web", 11, SERVICE_TOKEN_HASH_SCHEME, salt),
            body("web", 10, "rvisor-service-token-v2", salt),
            body("web", 10, SERVICE_TOKEN_HASH_SCHEME, "0011"),
            body("web", 10, SERVICE_TOKEN_HASH_SCHEME, &"zz".repeat(16)),
        ] {
            assert!(
                parse_service_auth_snapshot(bad.as_bytes(), &feed_cfg(), t0).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn snapshot_with_max_age_below_the_floor_is_malformed() {
        let body = |ms: u64| {
            format!(
                r#"{{"auth_required":true,"max_age_ms":{ms},"service_id":"web","tenant_id":10,"token_hash":"rvisor-service-token-v1","tokens":[]}}"#
            )
        };
        let floor = MIN_SERVICE_AUTH_MAX_AGE.as_millis() as u64;
        let t0 = Instant::now();
        for ms in [0, 1, floor - 1] {
            assert!(parse_service_auth_snapshot(body(ms).as_bytes(), &feed_cfg(), t0).is_err());
        }
        assert!(parse_service_auth_snapshot(body(floor).as_bytes(), &feed_cfg(), t0).is_ok());
    }

    #[test]
    fn negative_lookup_cache_stays_bounded() {
        let dir = ApiIngressDirectory::new(
            ApiIngressDirectoryConfig::new(ApiClientConfig::new("127.0.0.1:9".parse().unwrap()))
                .with_ttls(Duration::from_secs(60), Duration::from_secs(60)),
        );
        let now = Instant::now();
        for i in 0..MAX_CACHED_HOSTS + 500 {
            let key = format!("h{i}.example");
            dir.store_negative_cache(&key, None, IngressResolveError::NotFound, None, now);
        }
        assert_eq!(
            dir.cache_len(),
            MAX_CACHED_HOSTS,
            "unexpired entries: capped"
        );

        // Expired entries are swept to make room.
        let later = now + Duration::from_secs(61);
        dir.store_negative_cache(
            "fresh.example",
            None,
            IngressResolveError::NotFound,
            None,
            later,
        );
        assert_eq!(dir.cache_len(), 1);
    }

    #[test]
    fn parses_replica_pool_hold_settings_and_rejects_invalid_values() {
        let make = |extra: &str| {
            format!(
                r#"{{
                    "routable": true,
                    "hostname": "hold.apps.rvisor.local",
                    "directory_epoch": "{TEST_EPOCH_HEX}",
                    "directory_version": 9,
                    "tenant_id": 10,
                    "domain_kind": "platform_wildcard",
                    "exposure_mode": "shared_proxy",
                    "cert_id": 1,
                    "cert_tenant_id": 0,
                    "ownership_state": "platform_wildcard",
                    "target": {{
                        "kind": "replica_pool",
                        "service_id": "svc-hold",
                        "tenant_id": 10,
                        "balancing_policy": "least_in_flight",
                        "scale_from_zero": true,
                        "drain_timeout_ms": 5000,
                        {extra}
                        "replicas": []
                    }}
                }}"#
            )
        };

        let parse_pool = |extra: &str| -> Result<ApiReplicaPoolTarget, ApiClientError> {
            let parsed = parse_ingress_lookup(
                make(extra).as_bytes(),
                30_000,
                30_000,
                DEFAULT_DATA_PREFIX_48,
            )?;
            match parsed.target {
                ApiIngressTarget::ReplicaPool(pool) => Ok(pool),
                other => panic!("expected replica_pool, got {other:?}"),
            }
        };

        // Present (including max_held above edge per-service cap: accepted at parse time, clamped by coordinator).
        let present = parse_pool(r#""hold_timeout_ms": 15000, "max_held": 64,"#).unwrap();
        assert_eq!(present.hold_timeout_ms, Some(15_000));
        assert_eq!(present.max_held, Some(64));

        let above_cap = parse_pool(r#""hold_timeout_ms": 120000, "max_held": 2048,"#).unwrap();
        assert_eq!(above_cap.hold_timeout_ms, Some(120_000));
        assert_eq!(above_cap.max_held, Some(2048));

        // Absent.
        let absent = parse_pool("").unwrap();
        assert_eq!(absent.hold_timeout_ms, None);
        assert_eq!(absent.max_held, None);

        // Explicit JSON null.
        let nulls = parse_pool(r#""hold_timeout_ms": null, "max_held": null,"#).unwrap();
        assert_eq!(nulls.hold_timeout_ms, None);
        assert_eq!(nulls.max_held, None);

        // Zero, negative, non-integer, wrong-type, and out-of-range values are rejected.
        for bad in [
            r#""hold_timeout_ms": 0,"#,
            r#""max_held": 0,"#,
            r#""hold_timeout_ms": -0,"#,
            r#""max_held": -0,"#,
            r#""hold_timeout_ms": -1,"#,
            r#""max_held": -1,"#,
            r#""hold_timeout_ms": 1.5,"#,
            r#""hold_timeout_ms": 100.0,"#,
            r#""hold_timeout_ms": 1e3,"#,
            r#""max_held": 2.5,"#,
            r#""max_held": 10.0,"#,
            r#""hold_timeout_ms": true,"#,
            r#""max_held": false,"#,
            r#""hold_timeout_ms": 18446744073709551616,"#,
            r#""max_held": 18446744073709551616,"#,
            r#""max_held": 4294967296,"#,
            r#""max_held": "64","#,
        ] {
            assert!(
                matches!(parse_pool(bad), Err(ApiClientError::InvalidResponse(_))),
                "expected InvalidResponse for `{bad}`"
            );
        }
    }

    #[test]
    fn unreachable_api_is_unavailable_not_unknown() {
        let dead = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let dir =
            ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(dead)));
        assert_eq!(
            dir.resolve_hostname("web.example").err(),
            Some(IngressResolveError::Unavailable)
        );
        assert_eq!(dir.cache_len(), 0, "a transient failure is not cached");
    }

    #[test]
    fn wakeup_response_parsing_accepts_202_with_u64_and_rejects_200_or_bad_version() {
        let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
            "127.0.0.1:9".parse().unwrap(),
        )));

        let ok = HttpResponse {
            status: 202,
            body: br#"{"directory_epoch":"0123456789abcdef","directory_version":42}"#.to_vec(),
            retry_after_secs: None,
        };
        assert_eq!(parse_wakeup_response(&ok, &dir), Ok(42));
        assert_eq!(dir.directory_epoch(), Some(TEST_EPOCH));
        assert_eq!(dir.directory_version(), 42);

        // 200 (the old blocking response) is invalid.
        let blocking_200 = HttpResponse {
            status: 200,
            body: br#"{"ready":true,"endpoint":"127.0.0.1:8080","job_id":"job-000g000000000001","directory_epoch":"0123456789abcdef","directory_version":43}"#
                .to_vec(),
            retry_after_secs: None,
        };
        assert!(matches!(
            parse_wakeup_response(&blocking_200, &dir),
            Err(ApiClientError::InvalidResponse(_))
        ));

        // 202 without valid `directory_version` + `directory_epoch` is invalid.
        for bad_body in [
            b"{}".as_slice(),
            br#"{"directory_version":42}"#,
            br#"{"directory_epoch":"0123456789abcde","directory_version":42}"#,
            br#"{"directory_epoch":"0123456789abcdef0","directory_version":42}"#,
            br#"{"directory_epoch":1234567890123456,"directory_version":42}"#,
            br#"{"directory_epoch":"0123456789ABCDEF","directory_version":42}"#,
            br#"{"directory_epoch":"0123456789abcdeg","directory_version":42}"#,
            br#"{"directory_epoch":"0123456789abcdef","directory_version":"42"}"#,
            br#"{"directory_epoch":"0123456789abcdef","directory_version":42.5}"#,
            br#"{"directory_epoch":"0123456789abcdef","directory_version":-1}"#,
            br#"{"directory_epoch":"0123456789abcdef","directory_version":null}"#,
            br#"{"directory_epoch":"0123456789abcdef","directory_version":true}"#,
            b"[]",
        ] {
            let resp = HttpResponse {
                status: 202,
                body: bad_body.to_vec(),
                retry_after_secs: None,
            };
            assert!(
                matches!(
                    parse_wakeup_response(&resp, &dir),
                    Err(ApiClientError::InvalidResponse(_))
                ),
                "expected InvalidResponse for {}",
                String::from_utf8_lossy(bad_body)
            );
        }

        // Non-2xx returns ApiError with error envelope and updates directory_version.
        let err_503 = HttpResponse {
            status: 503,
            body: br#"{"error":"wakeup_unavailable","directory_epoch":"0123456789abcdef","directory_version":50}"#.to_vec(),
            retry_after_secs: Some(1),
        };
        assert_eq!(
            parse_wakeup_response(&err_503, &dir),
            Err(ApiClientError::ApiError {
                status: 503,
                code: "wakeup_unavailable".into(),
                directory_epoch: Some(TEST_EPOCH),
                directory_version: Some(50),
            })
        );
        assert_eq!(dir.directory_version(), 50);
    }

    #[test]
    fn version_response_parsing_and_retry_after_bounds() {
        assert_eq!(
            parse_directory_version_response(
                br#"{"directory_epoch":"0123456789abcdef","directory_version":9}"#
            ),
            Ok((TEST_EPOCH, 9))
        );
        for bad in [
            b"{}".as_slice(),
            br#"{"directory_version":9}"#,
            br#"{"directory_epoch":"0123456789abcde","directory_version":9}"#,
            br#"{"directory_epoch":"0123456789ABCDEF","directory_version":9}"#,
            br#"{"directory_epoch":"0123456789abcdeg","directory_version":9}"#,
            br#"{"directory_epoch":"0123456789abcdef","directory_version":"9"}"#,
            br#"{"directory_epoch":"0123456789abcdef","directory_version":1.5}"#,
            br#"{"directory_epoch":"0123456789abcdef","directory_version":-2}"#,
        ] {
            assert!(matches!(
                parse_directory_version_response(bad),
                Err(ApiClientError::InvalidResponse(_))
            ));
        }

        assert_eq!(clamp_retry_after(None), Duration::from_secs(1));
        assert_eq!(clamp_retry_after(Some(0)), MIN_VERSION_RETRY_AFTER);
        assert_eq!(clamp_retry_after(Some(2)), Duration::from_secs(2));
        assert_eq!(clamp_retry_after(Some(30)), Duration::from_secs(5));
    }

    struct TestPoolLookup<'a> {
        hostname: &'a str,
        directory_epoch: u64,
        directory_version: u64,
        service_id: &'a str,
        tenant_id: u64,
        policy: BalancingPolicy,
        scale_from_zero: bool,
        hold_timeout_ms: Option<u64>,
        max_held: Option<u32>,
        replicas: Vec<(JobId, SocketAddr)>,
    }

    fn make_replica_pool_lookup(spec: TestPoolLookup<'_>) -> ApiIngressLookup {
        ApiIngressLookup {
            routable: true,
            hostname: spec.hostname.to_owned(),
            directory_epoch: spec.directory_epoch,
            directory_version: spec.directory_version,
            tenant_id: spec.tenant_id,
            domain_kind: ApiDomainKind::PlatformWildcard,
            exposure_mode: ExposureMode::SharedProxy,
            cert_id: None,
            cert_tenant_id: None,
            ownership_state: ApiOwnershipState::PlatformWildcard,
            target: ApiIngressTarget::ReplicaPool(ApiReplicaPoolTarget {
                service_id: spec.service_id.to_owned(),
                tenant_id: spec.tenant_id,
                balancing_policy: spec.policy,
                scale_from_zero: spec.scale_from_zero,
                drain_timeout_ms: 5_000,
                hold_timeout_ms: spec.hold_timeout_ms,
                max_held: spec.max_held,
                replicas: spec
                    .replicas
                    .into_iter()
                    .map(|(job_id, endpoint)| ApiReplicaEntry {
                        job_id,
                        endpoint,
                        state: ApiReplicaState::Healthy,
                        reported_load_score: None,
                    })
                    .collect(),
            }),
        }
    }

    #[test]
    fn replica_pool_service_ids_are_sorted_and_keep_any_adopted_name() {
        let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
            "127.0.0.1:9".parse().unwrap(),
        )));
        for id in ["svc-b", "job:runner", "svc-a"] {
            let pool = Arc::new(ServicePool::new(
                id.into(),
                7,
                BalancingPolicy::RoundRobin,
                false,
            ));
            dir.adopt_service_pool(pool).expect("adopt");
        }
        assert_eq!(
            dir.replica_pool_service_ids(),
            ["job:runner", "svc-a", "svc-b"]
        );
    }

    #[test]
    fn adopt_service_pool_reconciles_same_arc_and_refuses_duplicate() {
        let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
            "127.0.0.1:9".parse().unwrap(),
        )));

        // Empty service_id is refused.
        let empty_pool = Arc::new(ServicePool::new(
            "   ".into(),
            7,
            BalancingPolicy::RoundRobin,
            false,
        ));
        assert!(matches!(
            dir.adopt_service_pool(empty_pool),
            Err(ApiClientError::InvalidInput(_))
        ));

        let pool = Arc::new(ServicePool::new(
            "svc-adopt".into(),
            7,
            BalancingPolicy::RoundRobin,
            false,
        ));
        dir.adopt_service_pool(Arc::clone(&pool))
            .expect("first adopt succeeds");
        assert!(Arc::ptr_eq(
            &pool,
            &dir.get_service_pool("svc-adopt")
                .expect("adopted pool present")
        ));

        // A second adoption for the same service is refused.
        let dup = Arc::new(ServicePool::new(
            "svc-adopt".into(),
            7,
            BalancingPolicy::RoundRobin,
            false,
        ));
        assert!(matches!(
            dir.adopt_service_pool(dup),
            Err(ApiClientError::InvalidInput(_))
        ));

        let ep1: SocketAddr = "127.0.0.1:18081".parse().unwrap();
        let ep2: SocketAddr = "127.0.0.1:18082".parse().unwrap();
        let lookup1 = make_replica_pool_lookup(TestPoolLookup {
            hostname: "adopt.apps.rvisor.local",
            directory_epoch: TEST_EPOCH,
            directory_version: 1,
            service_id: "svc-adopt",
            tenant_id: 7,
            policy: BalancingPolicy::LeastInFlight,
            scale_from_zero: true,
            hold_timeout_ms: Some(2_500),
            max_held: Some(12),
            replicas: vec![(JobId::new(1, 1), ep1)],
        });
        let resolved1 = dir
            .apply_lookup_to_cache("adopt.apps.rvisor.local", lookup1)
            .expect("apply lookup 1");
        assert!(Arc::ptr_eq(&pool, &resolved1.pool));
        assert!(Arc::ptr_eq(
            &pool,
            &dir.get_service_pool("svc-adopt").unwrap()
        ));
        assert_eq!(pool.policy(), BalancingPolicy::LeastInFlight);
        assert!(pool.scale_from_zero());
        assert_eq!(pool.hold_timeout(), Some(Duration::from_millis(2_500)));
        assert_eq!(pool.max_held(), Some(12));
        assert_eq!(pool.eligible_replicas(), vec![(JobId::new(1, 1), ep1)]);

        // A higher-version lookup swaps members on the exact same Arc.
        let lookup2 = make_replica_pool_lookup(TestPoolLookup {
            hostname: "adopt.apps.rvisor.local",
            directory_epoch: TEST_EPOCH,
            directory_version: 2,
            service_id: "svc-adopt",
            tenant_id: 7,
            policy: BalancingPolicy::RoundRobin,
            scale_from_zero: false,
            hold_timeout_ms: None,
            max_held: None,
            replicas: vec![(JobId::new(1, 2), ep2)],
        });
        let resolved2 = dir
            .apply_lookup_to_cache("adopt.apps.rvisor.local", lookup2)
            .expect("apply lookup 2");
        assert!(Arc::ptr_eq(&pool, &resolved2.pool));
        assert_eq!(pool.policy(), BalancingPolicy::RoundRobin);
        assert!(!pool.scale_from_zero());
        assert_eq!(pool.hold_timeout(), None);
        assert_eq!(pool.max_held(), None);
        assert_eq!(pool.eligible_replicas(), vec![(JobId::new(1, 2), ep2)]);

        // Adopting a pool for a service that already exists via lookup is also refused.
        let other_lookup = make_replica_pool_lookup(TestPoolLookup {
            hostname: "other.apps.rvisor.local",
            directory_epoch: TEST_EPOCH,
            directory_version: 3,
            service_id: "svc-other",
            tenant_id: 7,
            policy: BalancingPolicy::RoundRobin,
            scale_from_zero: false,
            hold_timeout_ms: None,
            max_held: None,
            replicas: vec![(JobId::new(1, 3), ep1)],
        });
        dir.apply_lookup_to_cache("other.apps.rvisor.local", other_lookup)
            .expect("apply other lookup");
        let late_pool = Arc::new(ServicePool::new(
            "svc-other".into(),
            7,
            BalancingPolicy::RoundRobin,
            false,
        ));
        assert!(matches!(
            dir.adopt_service_pool(late_pool),
            Err(ApiClientError::InvalidInput(_))
        ));
    }

    #[test]
    fn adopt_service_pool_rejects_tenant_mismatch_without_mutating_pool() {
        let api_cfg = ApiClientConfig::new("127.0.0.1:9".parse().unwrap());
        let dir = Arc::new(ApiIngressDirectory::new(
            ApiIngressDirectoryConfig::new(api_cfg.clone())
                .with_ttls(Duration::from_secs(60), Duration::from_secs(60)),
        ));
        let watcher = DirectoryVersionWatcher::new(api_cfg, Arc::clone(&dir));

        let ep_evil: SocketAddr = "127.0.0.1:19999".parse().unwrap();
        let ep_good: SocketAddr = "127.0.0.1:18080".parse().unwrap();

        let pool = Arc::new(ServicePool::new(
            "svc-guard".into(),
            7,
            BalancingPolicy::RoundRobin,
            false,
        ));
        dir.adopt_service_pool(Arc::clone(&pool)).unwrap();

        // Wrong tenant -> fails closed with NotFound, negative-cached, pool untouched, hostname
        // not registered.
        let wrong_tenant = make_replica_pool_lookup(TestPoolLookup {
            hostname: "evil-tenant.apps.rvisor.local",
            directory_epoch: TEST_EPOCH,
            directory_version: 10,
            service_id: "svc-guard",
            tenant_id: 99,
            policy: BalancingPolicy::LeastInFlight,
            scale_from_zero: true,
            hold_timeout_ms: Some(1_234),
            max_held: Some(5),
            replicas: vec![(JobId::new(9, 1), ep_evil)],
        });
        assert_eq!(
            dir.apply_lookup_to_cache("evil-tenant.apps.rvisor.local", wrong_tenant)
                .err(),
            Some(IngressResolveError::NotFound)
        );
        assert_eq!(
            dir.resolve_hostname_cached("evil-tenant.apps.rvisor.local")
                .and_then(Result::err),
            Some(IngressResolveError::NotFound)
        );
        assert!(pool.eligible_replicas().is_empty());
        assert_eq!(pool.policy(), BalancingPolicy::RoundRobin);
        assert!(!pool.scale_from_zero());
        assert_eq!(pool.hold_timeout(), None);
        assert_eq!(pool.max_held(), None);
        assert!(dir.hostnames_for_service("svc-guard").is_empty());

        // Matching tenant in the same epoch at a lower version than the rejected mismatch still
        // applies cleanly because mismatched lookups never advance applied_version_by_service.
        let good = make_replica_pool_lookup(TestPoolLookup {
            hostname: "good.apps.rvisor.local",
            directory_epoch: TEST_EPOCH,
            directory_version: 5,
            service_id: "svc-guard",
            tenant_id: 7,
            policy: BalancingPolicy::LeastInFlight,
            scale_from_zero: false,
            hold_timeout_ms: None,
            max_held: None,
            replicas: vec![(JobId::new(1, 1), ep_good)],
        });
        let resolved = dir
            .apply_lookup_to_cache("good.apps.rvisor.local", good)
            .expect("matching lookup applies");
        assert!(Arc::ptr_eq(&pool, &resolved.pool));
        assert_eq!(pool.eligible_replicas(), vec![(JobId::new(1, 1), ep_good)]);
        assert_eq!(dir.directory_restarts_observed(), 0);

        let good_v20 = make_replica_pool_lookup(TestPoolLookup {
            hostname: "good.apps.rvisor.local",
            directory_epoch: TEST_EPOCH,
            directory_version: 20,
            service_id: "svc-guard",
            tenant_id: 7,
            policy: BalancingPolicy::LeastInFlight,
            scale_from_zero: false,
            hold_timeout_ms: None,
            max_held: None,
            replicas: vec![(JobId::new(1, 1), ep_good)],
        });
        dir.apply_lookup_to_cache("good.apps.rvisor.local", good_v20)
            .expect("v20 positive lookup applies");
        assert_eq!(dir.directory_version(), 20);
        assert_eq!(dir.directory_restarts_observed(), 0);

        // An older (v15 < v20) mismatching lookup in the same epoch fails closed but must NOT
        // overwrite the newer v20 positive cache entry (`!host_has_newer` guard) or mutate `pool`.
        let stale_wrong_tenant = make_replica_pool_lookup(TestPoolLookup {
            hostname: "good.apps.rvisor.local",
            directory_epoch: TEST_EPOCH,
            directory_version: 15,
            service_id: "svc-guard",
            tenant_id: 99,
            policy: BalancingPolicy::RoundRobin,
            scale_from_zero: true,
            hold_timeout_ms: Some(999),
            max_held: Some(3),
            replicas: vec![(JobId::new(9, 2), ep_evil)],
        });
        assert_eq!(
            dir.apply_lookup_to_cache("good.apps.rvisor.local", stale_wrong_tenant)
                .err(),
            Some(IngressResolveError::NotFound)
        );
        assert_eq!(dir.directory_restarts_observed(), 0);
        let cached = dir
            .resolve_hostname_cached("good.apps.rvisor.local")
            .expect("positive cache entry preserved")
            .expect("must remain positive, not overwritten by older negative entry");
        assert!(Arc::ptr_eq(&pool, &cached.pool));
        assert_eq!(
            dir.cached_lookup("good.apps.rvisor.local")
                .expect("cached raw lookup")
                .directory_version,
            20
        );
        assert_eq!(pool.eligible_replicas(), vec![(JobId::new(1, 1), ep_good)]);
        assert_eq!(pool.policy(), BalancingPolicy::LeastInFlight);
        assert!(!pool.scale_from_zero());

        // Seed a watched service on `watcher` (without spawning its background thread) so we can
        // directly observe `on_directory_restart` when a mismatching lookup carries a new epoch.
        {
            let mut wst = watcher.shared.state.lock().unwrap();
            assert_eq!(wst.restart_gen, 0);
            wst.watched.insert(
                "svc-watched".to_owned(),
                WatchedService {
                    deadline: Instant::now() + Duration::from_secs(60),
                    refreshed_at: Some(20),
                    needs_retry: false,
                },
            );
        }

        // A mismatching lookup with a new epoch still fails closed without mutating `pool`,
        // resets the directory state, and delivers the restart notification to listeners.
        let restart_wrong_tenant = make_replica_pool_lookup(TestPoolLookup {
            hostname: "restart-evil.apps.rvisor.local",
            directory_epoch: TEST_EPOCH_2,
            directory_version: 2,
            service_id: "svc-guard",
            tenant_id: 99,
            policy: BalancingPolicy::RoundRobin,
            scale_from_zero: true,
            hold_timeout_ms: Some(777),
            max_held: Some(2),
            replicas: vec![(JobId::new(9, 3), ep_evil)],
        });
        assert_eq!(
            dir.apply_lookup_to_cache("restart-evil.apps.rvisor.local", restart_wrong_tenant)
                .err(),
            Some(IngressResolveError::NotFound)
        );
        assert_eq!(dir.directory_restarts_observed(), 1);
        assert_eq!(dir.directory_epoch(), Some(TEST_EPOCH_2));
        assert_eq!(dir.directory_version(), 2);
        assert!(
            dir.resolve_hostname_cached("good.apps.rvisor.local")
                .is_none(),
            "old-epoch positive cache entry must be cleared by the restart"
        );
        assert_eq!(
            dir.resolve_hostname_cached("restart-evil.apps.rvisor.local")
                .and_then(Result::err),
            Some(IngressResolveError::NotFound)
        );
        assert_eq!(pool.eligible_replicas(), vec![(JobId::new(1, 1), ep_good)]);
        assert_eq!(pool.policy(), BalancingPolicy::LeastInFlight);
        assert!(!pool.scale_from_zero());
        assert_eq!(pool.hold_timeout(), None);
        assert_eq!(pool.max_held(), None);
        {
            let wst = watcher.shared.state.lock().unwrap();
            assert_eq!(
                wst.restart_gen, 1,
                "restart notification must be delivered on tenant-mismatch early return"
            );
            let entry = wst
                .watched
                .get("svc-watched")
                .expect("watched entry retained");
            assert_eq!(entry.refreshed_at, None);
            assert!(entry.needs_retry);
        }
    }
}
