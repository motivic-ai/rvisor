//! HTTP/1.1 [`AliasFetch`] client for `GET /internal/v1/aliases?network_id=<u64>&alias=<name>`
//! and non-blocking [`ResolvingAliasDirectory`] implementing [`AliasDirectory`].

use std::cmp::Ordering;
use std::fmt;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use rvisor_protocol::{JobId, ProjectId};

use crate::api_http::{ActiveStreams, json, validate_http_client_config};
use crate::dns::AliasDirectory;
use crate::policy::normalize_domain;
use crate::resolver_cache::{
    AsyncLruResolver, FetchOutcome, LookupAnswer, ResolverCacheConfig, ResolverCacheStats,
};
use crate::switch::{MonotonicClock, SystemMonotonicClock};

/// Default TCP connect timeout for [`ApiAliasFetch`].
pub const DEFAULT_API_ALIAS_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Default total I/O timeout for one HTTP request/response exchange in [`ApiAliasFetch`].
pub const DEFAULT_API_ALIAS_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Default maximum HTTP response size (headers + body, 64 KiB) accepted by [`ApiAliasFetch`].
pub const DEFAULT_API_ALIAS_MAX_RESPONSE_BYTES: usize = 65_536;

/// Default age after which a positive alias entry triggers a background refresh while still
/// being served.
pub const DEFAULT_ALIAS_REFRESH_AFTER: Duration = Duration::from_secs(10);

/// Default maximum age for serving a stale positive alias entry without a successful refresh.
pub const DEFAULT_ALIAS_MAX_STALE: Duration = Duration::from_secs(60);

/// Default duration for remembering an authoritative negative (`Ok(None)`) alias lookup result.
pub const DEFAULT_ALIAS_NEGATIVE_TTL: Duration = Duration::from_secs(1);

/// Default per-alias backoff duration after a failed (`Err`) fetch.
pub const DEFAULT_ALIAS_ERROR_BACKOFF: Duration = Duration::from_millis(500);

/// Default cap on queued plus in-flight background alias fetches.
pub const DEFAULT_ALIAS_MAX_PENDING: usize = 1024;

/// Default cap on outstanding alias fetches charged to one requester.
pub const DEFAULT_ALIAS_MAX_PENDING_PER_REQUESTER: usize = 32;

/// Default cap on total entries held in [`ResolvingAliasDirectory`].
pub const DEFAULT_ALIAS_MAX_ENTRIES: usize = 65_536;

/// Default number of background alias resolver threads.
pub const DEFAULT_ALIAS_WORKERS: usize = 2;

/// Maximum ASCII byte length of a DNS alias label (RFC 1035).
const MAX_ALIAS_LABEL_LEN: usize = 63;

// ===========================================================================
// Error, Record, and Fetch Trait
// ===========================================================================

/// Error returned by [`AliasFetch::fetch`] when the upstream alias directory could not be queried
/// or returned an invalid response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AliasFetchError {
    message: String,
}

impl AliasFetchError {
    /// Construct a fetch error with a short human-readable message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Short description of why the alias query failed.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for AliasFetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AliasFetchError {}

/// Resolved alias ownership and target job returned by [`AliasFetch::fetch`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct AliasRecord {
    pub tenant_id: ProjectId,
    pub job_id: JobId,
}

/// Blocking source of truth for network/mesh-scoped DNS aliases.
///
/// Implementations may perform network I/O; [`ResolvingAliasDirectory`] calls [`Self::fetch`]
/// exclusively from its background resolver threads with no internal lock held.
pub trait AliasFetch: Send + Sync {
    /// Query the directory for `(network_id, alias)`.
    ///
    /// - `Ok(Some(record))`: the alias resolves to `record.job_id` owned by `record.tenant_id`.
    /// - `Ok(None)`: the directory authoritatively reports no alias exists (e.g. HTTP 404).
    /// - `Err(err)`: the directory could not be reached or answered with an error.
    fn fetch(&self, network_id: u64, alias: &str) -> Result<Option<AliasRecord>, AliasFetchError>;
}

// ===========================================================================
// ApiAliasClientConfig & ApiAliasFetch
// ===========================================================================

/// Configuration for [`ApiAliasFetch`].
///
/// `bearer_token` is redacted in [`fmt::Debug`].
#[derive(Clone, Eq, PartialEq)]
pub struct ApiAliasClientConfig {
    /// Socket address of the `rvisor-infra-api` server (e.g. `127.0.0.1:8080`).
    pub base_addr: SocketAddr,
    /// Optional bearer token sent in `Authorization: Bearer <token>`.
    pub bearer_token: Option<String>,
    /// Maximum time to establish the TCP connection.
    pub connect_timeout: Duration,
    /// Total deadline for writing the request and reading the full response.
    pub io_timeout: Duration,
    /// Maximum HTTP response size in bytes (header block and body).
    pub max_response_bytes: usize,
}

impl ApiAliasClientConfig {
    /// Construct a default configuration targeting `base_addr`.
    pub fn new(base_addr: SocketAddr) -> Self {
        Self {
            base_addr,
            bearer_token: None,
            connect_timeout: DEFAULT_API_ALIAS_CONNECT_TIMEOUT,
            io_timeout: DEFAULT_API_ALIAS_IO_TIMEOUT,
            max_response_bytes: DEFAULT_API_ALIAS_MAX_RESPONSE_BYTES,
        }
    }

    /// Set the `Authorization: Bearer <token>` credential.
    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }

    /// Override `connect_timeout` and `io_timeout`.
    pub fn with_timeouts(mut self, connect_timeout: Duration, io_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self.io_timeout = io_timeout;
        self
    }

    /// Override `max_response_bytes`.
    pub fn with_max_response_bytes(mut self, max_response_bytes: usize) -> Self {
        self.max_response_bytes = max_response_bytes;
        self
    }

    /// Validate all configuration fields before constructing [`ApiAliasFetch`].
    pub fn validate(&self) -> Result<(), AliasFetchError> {
        validate_http_client_config(
            self.base_addr,
            self.bearer_token.as_deref(),
            self.connect_timeout,
            self.io_timeout,
            self.max_response_bytes,
        )
        .map_err(AliasFetchError::new)
    }
}

impl fmt::Debug for ApiAliasClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiAliasClientConfig")
            .field("base_addr", &self.base_addr)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "<redacted>"),
            )
            .field("connect_timeout", &self.connect_timeout)
            .field("io_timeout", &self.io_timeout)
            .field("max_response_bytes", &self.max_response_bytes)
            .finish()
    }
}

/// Blocking HTTP/1.1 [`AliasFetch`] client for
/// `GET /internal/v1/aliases?network_id=<u64>&alias=<name>`.
pub struct ApiAliasFetch {
    config: ApiAliasClientConfig,
    streams: ActiveStreams,
}

impl fmt::Debug for ApiAliasFetch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiAliasFetch")
            .field("config", &self.config)
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl ApiAliasFetch {
    /// Validate `config` and construct a new [`ApiAliasFetch`] client.
    pub fn new(config: ApiAliasClientConfig) -> Result<Self, AliasFetchError> {
        config.validate()?;
        Ok(Self {
            config,
            streams: ActiveStreams::new("alias"),
        })
    }

    /// Return a reference to the client's validated configuration.
    pub fn config(&self) -> &ApiAliasClientConfig {
        &self.config
    }

    /// Returns `true` if [`Self::cancel`] has been called.
    pub fn is_cancelled(&self) -> bool {
        self.streams.is_cancelled()
    }

    /// Mark the client cancelled and shut down every in-flight TCP stream so blocked
    /// [`AliasFetch::fetch`] calls unblock promptly.
    ///
    /// Subsequent [`AliasFetch::fetch`] calls fail immediately without opening a socket.
    pub fn cancel(&self) {
        self.streams.cancel();
    }
}

impl Drop for ApiAliasFetch {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl AliasFetch for ApiAliasFetch {
    fn fetch(&self, network_id: u64, alias: &str) -> Result<Option<AliasRecord>, AliasFetchError> {
        let normalized = normalize_and_validate_alias(alias)?;
        let encoded = percent_encode_query_value(&normalized);
        let target = format!("/internal/v1/aliases?network_id={network_id}&alias={encoded}");

        let resp = self
            .streams
            .get(
                self.config.base_addr,
                self.config.bearer_token.as_deref(),
                self.config.connect_timeout,
                self.config.io_timeout,
                self.config.max_response_bytes,
                &target,
            )
            .map_err(AliasFetchError::new)?;

        match resp.status {
            200 => parse_alias_record(network_id, &normalized, &resp.body).map(Some),
            404 => Ok(None),
            status => Err(AliasFetchError::new(format!(
                "alias API returned HTTP {status}"
            ))),
        }
    }
}

// ===========================================================================
// Alias Normalization, Percent-Encoding, and JSON Decoding
// ===========================================================================

/// Normalize and validate a DNS alias label (`1..=63` ASCII bytes, `[a-z0-9-]`, no leading or
/// trailing `-`, no ASCII control characters).
fn normalize_and_validate_alias(raw: &str) -> Result<String, AliasFetchError> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(AliasFetchError::new(
            "alias must not contain ASCII control characters",
        ));
    }
    let normalized = normalize_domain(raw);
    if normalized.is_empty() {
        return Err(AliasFetchError::new("alias must not be empty"));
    }
    if normalized.len() > MAX_ALIAS_LABEL_LEN {
        return Err(AliasFetchError::new(format!(
            "alias exceeds maximum {MAX_ALIAS_LABEL_LEN} ASCII bytes"
        )));
    }
    let bytes = normalized.as_bytes();
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return Err(AliasFetchError::new("alias must not start or end with `-`"));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(AliasFetchError::new(
            "alias contains invalid DNS label characters",
        ));
    }
    Ok(normalized)
}

/// Defensively percent-encode any byte outside RFC 3986 unreserved characters
/// (`ALPHA / DIGIT / "-" / "." / "_" / "~"`).
fn percent_encode_query_value(s: &str) -> String {
    rvisor_common::http1::percent_encode(s)
}

fn parse_alias_record(
    expected_network_id: u64,
    expected_alias: &str,
    body: &[u8],
) -> Result<AliasRecord, AliasFetchError> {
    let value = json::parse_bytes(body).map_err(AliasFetchError::new)?;
    let obj = value
        .as_object()
        .ok_or_else(|| AliasFetchError::new("alias response must be a JSON object"))?;

    let network_id = json::required_u64(obj, "network_id").map_err(AliasFetchError::new)?;
    if network_id != expected_network_id {
        return Err(AliasFetchError::new(format!(
            "alias response network_id {network_id} does not match requested {expected_network_id}"
        )));
    }

    let tenant_id = json::required_u64(obj, "tenant_id").map_err(AliasFetchError::new)?;

    let job_id_str = json::required_str(obj, "job_id").map_err(AliasFetchError::new)?;
    let job_id = JobId::from_str(job_id_str)
        .map_err(|e| AliasFetchError::new(format!("invalid job_id in alias response: {e}")))?;
    if job_id.is_zero() {
        return Err(AliasFetchError::new(
            "alias response job_id must not be zero",
        ));
    }

    if let Some(alias_val) = obj.get("alias") {
        let resp_alias = alias_val
            .as_str()
            .ok_or_else(|| AliasFetchError::new("field `alias` must be a string"))?;
        if !resp_alias.eq_ignore_ascii_case(expected_alias) {
            return Err(AliasFetchError::new(format!(
                "alias response alias `{resp_alias}` does not match requested `{expected_alias}`"
            )));
        }
    }

    Ok(AliasRecord { tenant_id, job_id })
}

// ===========================================================================
// ResolvingAliasDirectory
// ===========================================================================

/// Non-blocking result of [`ResolvingAliasDirectory::resolve_alias_or_pending`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum AliasAnswer {
    /// Cached positive alias belonging to the querying tenant.
    Found(JobId),
    /// Authoritatively absent, owned by another tenant, invalid alias, under backoff, or
    /// dropped due to pending queue / per-requester caps.
    Absent,
    /// Cache miss (or expired beyond `max_stale`) with a background fetch queued or in flight.
    Pending,
}

/// Configuration for [`ResolvingAliasDirectory`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct AliasResolverConfig {
    /// Age after which a positive entry is still served while a background refresh is enqueued
    /// (clamped to `max_stale`).
    pub refresh_after: Duration,
    /// Maximum age after which an unrefreshed positive entry is no longer returned.
    pub max_stale: Duration,
    /// Duration to remember an authoritative `Ok(None)` result without re-fetching.
    pub negative_ttl: Duration,
    /// Per-alias backoff after an `Err` fetch result before querying again.
    pub error_backoff: Duration,
    /// Maximum number of distinct `(network_id, alias)` keys queued or in flight simultaneously.
    pub max_pending: usize,
    /// Maximum number of outstanding fetches charged to one requester (see
    /// [`ResolvingAliasDirectory::resolve_alias_or_pending_for`]). 0 is treated as 1; a value
    /// above `max_pending` as `max_pending`.
    pub max_pending_per_requester: usize,
    /// Maximum total entries (positive, negative, and error marks) kept in memory.
    pub max_entries: usize,
    /// Number of background resolver threads (clamped to at least 1).
    pub workers: usize,
}

impl Default for AliasResolverConfig {
    fn default() -> Self {
        Self {
            refresh_after: DEFAULT_ALIAS_REFRESH_AFTER,
            max_stale: DEFAULT_ALIAS_MAX_STALE,
            negative_ttl: DEFAULT_ALIAS_NEGATIVE_TTL,
            error_backoff: DEFAULT_ALIAS_ERROR_BACKOFF,
            max_pending: DEFAULT_ALIAS_MAX_PENDING,
            max_pending_per_requester: DEFAULT_ALIAS_MAX_PENDING_PER_REQUESTER,
            max_entries: DEFAULT_ALIAS_MAX_ENTRIES,
            workers: DEFAULT_ALIAS_WORKERS,
        }
    }
}

/// Point-in-time snapshot of [`ResolvingAliasDirectory`] counters and occupancy.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct AliasResolverStats {
    /// Lookups answered from a fresh positive entry (age < `refresh_after`) for the owning tenant.
    pub hits: u64,
    /// Lookups answered from a stale positive entry (`refresh_after` <= age < `max_stale`) for
    /// the owning tenant.
    pub stale_hits: u64,
    /// Lookups (misses or stale refreshes) that enqueued a background fetch.
    pub misses_enqueued: u64,
    /// Lookups that wanted to enqueue a fetch but were dropped because `max_pending` was reached.
    pub misses_dropped_full: u64,
    /// Lookups that wanted to enqueue a fetch but were dropped because their requester already
    /// had `max_pending_per_requester` fetches outstanding.
    pub misses_dropped_requester: u64,
    /// Refreshes of a served entry not enqueued because the requester already had
    /// `max_pending_per_requester` fetches outstanding.
    pub refreshes_skipped_requester: u64,
    /// Lookups suppressed by an active negative (`Ok(None)`), error-backoff (`Err`), or
    /// cross-tenant ownership mismatch.
    pub negative_hits: u64,
    /// Background fetches that completed with `Ok(Some(_))`.
    pub fetches_ok: u64,
    /// Background fetches that completed with `Ok(None)`.
    pub fetches_not_found: u64,
    /// Background fetches that completed with `Err(_)`.
    pub fetches_failed: u64,
    /// Entries evicted from the table to enforce `max_entries`.
    pub evictions: u64,
    /// Current total entries in the in-memory table (positive, negative, and error marks).
    pub entries: usize,
    /// Current number of `(network_id, alias)` keys queued or in flight in the resolver.
    pub pending: usize,
    /// Current number of requesters with at least one outstanding fetch charged to them.
    pub requesters_charged: usize,
}

impl From<ResolverCacheStats> for AliasResolverStats {
    fn from(s: ResolverCacheStats) -> Self {
        Self {
            hits: s.hits,
            stale_hits: s.stale_hits,
            misses_enqueued: s.misses_enqueued,
            misses_dropped_full: s.misses_dropped_full,
            misses_dropped_requester: s.misses_dropped_requester,
            refreshes_skipped_requester: s.refreshes_skipped_requester,
            negative_hits: s.negative_hits,
            fetches_ok: s.fetches_ok,
            fetches_not_found: s.fetches_not_found,
            fetches_failed: s.fetches_failed,
            evictions: s.evictions,
            entries: s.entries,
            pending: s.pending,
            requesters_charged: s.requesters_charged,
        }
    }
}

type AliasKey = (u64, String);

/// Non-blocking [`AliasDirectory`] backed by background resolver threads.
///
/// Keyed by `(network_id, normalized_alias)` with strict tenant ownership checking on every
/// positive cache hit so an alias owned by tenant A never resolves for tenant B.
pub struct ResolvingAliasDirectory {
    inner: AsyncLruResolver<AliasKey, AliasRecord>,
}

impl ResolvingAliasDirectory {
    /// Construct a resolving alias directory using [`SystemMonotonicClock`] and spawn
    /// `config.workers` (at least 1) background resolver threads.
    pub fn new(fetcher: Arc<dyn AliasFetch>, config: AliasResolverConfig) -> Self {
        Self::with_clock(fetcher, config, Arc::new(SystemMonotonicClock::new()))
    }

    /// Construct a resolving alias directory with an explicit [`MonotonicClock`] and spawn
    /// `config.workers` (at least 1) background resolver threads.
    pub fn with_clock(
        fetcher: Arc<dyn AliasFetch>,
        config: AliasResolverConfig,
        clock: Arc<dyn MonotonicClock>,
    ) -> Self {
        let resolved_cfg = ResolverCacheConfig::new(
            config.refresh_after,
            config.max_stale,
            config.negative_ttl,
            config.error_backoff,
            config.max_pending,
            config.max_pending_per_requester,
            config.max_entries,
            config.workers,
        );
        let fetch_fn = Arc::new(move |key: &AliasKey| match fetcher.fetch(key.0, &key.1) {
            Ok(Some(record)) => FetchOutcome::Found(record),
            Ok(None) => FetchOutcome::NotFound,
            Err(_) => FetchOutcome::Failed,
        });
        Self {
            inner: AsyncLruResolver::new(
                "alias-resolver",
                resolved_cfg,
                clock,
                fetch_fn,
                |_, _| Ordering::Equal,
            ),
        }
    }

    /// Non-blocking alias lookup returning [`AliasAnswer::Found`], [`AliasAnswer::Pending`],
    /// or [`AliasAnswer::Absent`].
    pub fn resolve_alias_or_pending(
        &self,
        tenant_id: ProjectId,
        environment_id: u32,
        network_id: u64,
        alias: &str,
    ) -> AliasAnswer {
        self.answer(tenant_id, environment_id, network_id, alias, None)
    }

    /// Non-blocking alias lookup charging any newly enqueued background fetch against
    /// `requester`'s `max_pending_per_requester` quota.
    pub fn resolve_alias_or_pending_for(
        &self,
        tenant_id: ProjectId,
        environment_id: u32,
        network_id: u64,
        alias: &str,
        requester: JobId,
    ) -> AliasAnswer {
        self.answer(
            tenant_id,
            environment_id,
            network_id,
            alias,
            Some(requester),
        )
    }

    /// Seed or push a positive alias record obtained elsewhere.
    ///
    /// Returns `true` if stored, or `false` if `alias` is invalid or `max_entries == 0`.
    pub fn insert(&self, network_id: u64, alias: &str, record: AliasRecord) -> bool {
        let Ok(normalized) = normalize_and_validate_alias(alias) else {
            return false;
        };
        self.inner.insert((network_id, normalized), record)
    }

    /// Forget any cached entry, negative result, or error mark for `(network_id, alias)`.
    pub fn invalidate(&self, network_id: u64, alias: &str) -> bool {
        let Ok(normalized) = normalize_and_validate_alias(alias) else {
            return false;
        };
        self.inner.invalidate(&(network_id, normalized))
    }

    /// Register a wake hook called from a resolver thread, with no lock held (panics caught),
    /// whenever a fetch settles for a key that had no servable entry when the fetch started.
    #[allow(clippy::type_complexity)]
    pub fn set_on_resolved(&self, hook: Box<dyn Fn(u64, &str) + Send + Sync>) {
        self.inner
            .set_on_resolved(Arc::new(move |key: &AliasKey| hook(key.0, &key.1)));
    }

    /// Return a consistent snapshot of resolver counters and current table/queue occupancy.
    pub fn stats(&self) -> AliasResolverStats {
        self.inner.stats().into()
    }

    /// Stop all resolver threads promptly and join them. Idempotent.
    pub fn stop(&self) {
        self.inner.stop();
    }

    fn answer(
        &self,
        tenant_id: ProjectId,
        _environment_id: u32,
        network_id: u64,
        alias: &str,
        requester: Option<JobId>,
    ) -> AliasAnswer {
        let Ok(normalized) = normalize_and_validate_alias(alias) else {
            return AliasAnswer::Absent;
        };
        match self
            .inner
            .lookup((network_id, normalized), requester, |rec| {
                rec.tenant_id == tenant_id
            }) {
            LookupAnswer::Found(record) => AliasAnswer::Found(record.job_id),
            LookupAnswer::Pending => AliasAnswer::Pending,
            LookupAnswer::Absent => AliasAnswer::Absent,
        }
    }
}

impl AliasDirectory for ResolvingAliasDirectory {
    fn resolve_alias(
        &self,
        tenant_id: ProjectId,
        environment_id: u32,
        network_id: u64,
        alias: &str,
    ) -> Option<JobId> {
        match self.resolve_alias_or_pending(tenant_id, environment_id, network_id, alias) {
            AliasAnswer::Found(id) => Some(id),
            AliasAnswer::Pending | AliasAnswer::Absent => None,
        }
    }

    fn resolve_alias_or_pending(
        &self,
        tenant_id: ProjectId,
        environment_id: u32,
        network_id: u64,
        alias: &str,
        requester: JobId,
    ) -> AliasAnswer {
        self.resolve_alias_or_pending_for(tenant_id, environment_id, network_id, alias, requester)
    }
}

#[cfg(test)]
#[path = "api_alias_test.rs"]
mod tests;
