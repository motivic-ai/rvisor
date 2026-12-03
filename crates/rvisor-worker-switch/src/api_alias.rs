//! HTTP/1.1 [`AliasFetch`] client for `GET /v1/internal/aliases?network_id=<u64>&alias=<name>`
//! and non-blocking [`ResolvingAliasDirectory`] implementing [`AliasDirectory`].
//!
//! Pure-std, `#![forbid(unsafe_code)]`, zero external crate dependencies.
//!
//! # Architecture
//!
//! - [`ApiAliasFetch`] performs blocking HTTP/1.1 queries against `rvisor-infra-api`'s internal
//!   aliases endpoint with strict response size bounds, a total per-request I/O deadline across
//!   read/write loops, prompt cancellation of in-flight sockets, and strict HTTP/1.1 + RFC 8259
//!   JSON validation.
//! - [`ResolvingAliasDirectory`] sits between [`Switch`](crate::Switch)'s synchronous DNS proxy
//!   path and a slow [`AliasFetch`] backend: [`AliasDirectory::resolve_alias`],
//!   [`ResolvingAliasDirectory::resolve_alias_or_pending`], and
//!   [`ResolvingAliasDirectory::resolve_alias_or_pending_for`] only touch an in-memory bounded
//!   table under a short mutex critical section, while background worker threads perform blocking
//!   [`AliasFetch::fetch`] calls without holding any lock.
//!
//! # Lock order and shutdown
//!
//! Two mutexes exist in [`ResolvingAliasDirectory`] and are never nested:
//! - `shared.inner`: guards the in-memory slab table (index and two intrusive lists), pending
//!   queue / in-flight set, stats counters, `stopped` flag, and optional `on_resolved` hook.
//!   Never held across [`AliasFetch::fetch`], clock reads, condition-variable notifications, or
//!   the `on_resolved` hook (including dropping a replaced or stopped hook).
//! - `threads`: guards the worker thread [`JoinHandle`]s during shutdown. Worker threads never
//!   touch `threads`.

use std::collections::{HashMap, VecDeque};
use std::fmt::{self, Write as _};
use std::net::SocketAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::str::FromStr;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_protocol::{JobId, TenantId};

use crate::api_http::{ActiveStreams, json, validate_http_client_config};
use crate::dns::AliasDirectory;
use crate::policy::normalize_domain;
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
    pub tenant_id: TenantId,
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
/// `GET /v1/internal/aliases?network_id=<u64>&alias=<name>`.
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
        let target = format!("/v1/internal/aliases?network_id={network_id}&alias={encoded}");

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
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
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

type AliasKey = (u64, String);
type WakeHook = Arc<dyn Fn(u64, &str) + Send + Sync>;

#[derive(Copy, Clone, Debug)]
struct ResolvedConfig {
    refresh_after_ms: u64,
    max_stale_ms: u64,
    negative_ttl_ms: u64,
    error_backoff_ms: u64,
    max_pending: usize,
    max_pending_per_requester: usize,
    max_entries: usize,
}

impl ResolvedConfig {
    fn from_config(cfg: AliasResolverConfig) -> Self {
        let max_stale_ms = duration_to_ms(cfg.max_stale);
        let refresh_after_ms = duration_to_ms(cfg.refresh_after).min(max_stale_ms);
        Self {
            refresh_after_ms,
            max_stale_ms,
            negative_ttl_ms: duration_to_ms(cfg.negative_ttl),
            error_backoff_ms: duration_to_ms(cfg.error_backoff),
            max_pending: cfg.max_pending,
            max_pending_per_requester: cfg
                .max_pending_per_requester
                .max(1)
                .min(cfg.max_pending.max(1)),
            max_entries: cfg.max_entries,
        }
    }
}

fn duration_to_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[derive(Copy, Clone, Debug)]
enum EntryState {
    Positive {
        record: AliasRecord,
        fetched_at_ms: u64,
        /// Earliest timestamp at which a refresh may be enqueued after a failed refresh attempt.
        /// `0` means no backoff is active.
        retry_after_ms: u64,
        /// Monotonic store sequence assigned when this positive entry was stored, used to order
        /// concurrent `insert` calls against fetches that started earlier.
        seq: u64,
    },
    Negative {
        expires_at_ms: u64,
    },
    Error {
        expires_at_ms: u64,
    },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum ListKind {
    Marks,
    Positives,
}

impl EntryState {
    #[inline]
    fn list_kind(&self) -> ListKind {
        match *self {
            Self::Positive { .. } => ListKind::Positives,
            Self::Negative { .. } | Self::Error { .. } => ListKind::Marks,
        }
    }
}

#[derive(Copy, Clone, Debug, Default)]
struct ListEnds {
    head: Option<usize>,
    tail: Option<usize>,
}

#[derive(Clone, Debug)]
struct EntryNode {
    key: AliasKey,
    state: EntryState,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Slab-backed table with a `HashMap<AliasKey, usize>` index and two intrusive doubly linked
/// lists (`marks` and `positives`), evicting oldest marks before oldest positives in O(1).
struct AliasEntryTable {
    index: HashMap<AliasKey, usize>,
    slots: Vec<Option<EntryNode>>,
    free_list: Vec<usize>,
    marks: ListEnds,
    positives: ListEnds,
}

impl AliasEntryTable {
    fn new(max_entries: usize) -> Self {
        let prealloc = max_entries.min(DEFAULT_ALIAS_MAX_ENTRIES);
        Self {
            index: HashMap::with_capacity(prealloc),
            slots: Vec::with_capacity(prealloc),
            free_list: Vec::new(),
            marks: ListEnds::default(),
            positives: ListEnds::default(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.index.len()
    }

    #[inline]
    fn list_mut(&mut self, kind: ListKind) -> &mut ListEnds {
        match kind {
            ListKind::Marks => &mut self.marks,
            ListKind::Positives => &mut self.positives,
        }
    }

    #[inline]
    fn get(&self, key: &AliasKey) -> Option<&EntryState> {
        let &idx = self.index.get(key)?;
        self.slots[idx].as_ref().map(|node| &node.state)
    }

    /// Borrow an entry's state mutably in place without changing its `EntryState` variant.
    #[inline]
    fn get_mut(&mut self, key: &AliasKey) -> Option<&mut EntryState> {
        let &idx = self.index.get(key)?;
        self.slots[idx].as_mut().map(|node| &mut node.state)
    }

    fn unlink(&mut self, idx: usize, kind: ListKind) {
        let (prev, next) = {
            let node = self.slots[idx]
                .as_mut()
                .expect("unlink called on vacant slot");
            let prev = node.prev.take();
            let next = node.next.take();
            (prev, next)
        };

        match prev {
            Some(p) => {
                self.slots[p]
                    .as_mut()
                    .expect("prev node must be occupied")
                    .next = next;
            }
            None => {
                self.list_mut(kind).head = next;
            }
        }

        match next {
            Some(n) => {
                self.slots[n]
                    .as_mut()
                    .expect("next node must be occupied")
                    .prev = prev;
            }
            None => {
                self.list_mut(kind).tail = prev;
            }
        }
    }

    fn push_back(&mut self, idx: usize, kind: ListKind) {
        let old_tail = self.list_mut(kind).tail;
        {
            let node = self.slots[idx]
                .as_mut()
                .expect("push_back called on vacant slot");
            node.prev = old_tail;
            node.next = None;
        }

        match old_tail {
            Some(t) => {
                self.slots[t]
                    .as_mut()
                    .expect("tail node must be occupied")
                    .next = Some(idx);
            }
            None => {
                self.list_mut(kind).head = Some(idx);
            }
        }
        self.list_mut(kind).tail = Some(idx);
    }

    fn remove_slot(&mut self, idx: usize, kind: ListKind) {
        self.unlink(idx, kind);
        let node = self.slots[idx]
            .take()
            .expect("remove_slot called on vacant slot");
        self.index.remove(&node.key);
        self.free_list.push(idx);
    }

    fn evict_one(&mut self) -> bool {
        let Some((victim_idx, kind)) = self
            .marks
            .head
            .map(|idx| (idx, ListKind::Marks))
            .or_else(|| self.positives.head.map(|idx| (idx, ListKind::Positives)))
        else {
            return false;
        };
        self.remove_slot(victim_idx, kind);
        true
    }

    /// Store `state` for `key`, enforcing `max_entries`. Returns `(stored, evicted)`.
    fn store(&mut self, key: AliasKey, state: EntryState, max_entries: usize) -> (bool, bool) {
        if max_entries == 0 {
            return (false, false);
        }

        let new_kind = state.list_kind();

        if let Some(&idx) = self.index.get(&key) {
            let old_kind = self.slots[idx]
                .as_ref()
                .expect("indexed slot must be occupied")
                .state
                .list_kind();
            self.unlink(idx, old_kind);
            if let Some(node) = self.slots[idx].as_mut() {
                node.state = state;
            }
            self.push_back(idx, new_kind);
            return (true, false);
        }

        let evicted = if self.index.len() >= max_entries {
            self.evict_one()
        } else {
            false
        };

        let node = EntryNode {
            key: key.clone(),
            state,
            prev: None,
            next: None,
        };
        let idx = if let Some(free_idx) = self.free_list.pop() {
            self.slots[free_idx] = Some(node);
            free_idx
        } else {
            let new_idx = self.slots.len();
            self.slots.push(Some(node));
            new_idx
        };
        self.index.insert(key, idx);
        self.push_back(idx, new_kind);
        (true, evicted)
    }

    fn remove(&mut self, key: &AliasKey) -> bool {
        let Some(&idx) = self.index.get(key) else {
            return false;
        };
        let kind = self.slots[idx]
            .as_ref()
            .expect("indexed slot must be occupied")
            .state
            .list_kind();
        self.remove_slot(idx, kind);
        true
    }
}

#[derive(Copy, Clone, Debug)]
enum OutstandingState {
    Queued {
        notify_on_settle: bool,
        charged_to: Option<JobId>,
    },
    InFlight {
        start_seq: u64,
        invalidated: bool,
        notify_on_settle: bool,
        charged_to: Option<JobId>,
    },
}

struct Inner {
    table: AliasEntryTable,
    next_seq: u64,
    pending_queue: VecDeque<AliasKey>,
    outstanding: HashMap<AliasKey, OutstandingState>,
    charges: HashMap<JobId, usize>,
    stats: AliasResolverStats,
    on_resolved: Option<WakeHook>,
    stopped: bool,
}

impl Inner {
    fn new(max_pending: usize, max_entries: usize) -> Self {
        let prealloc_pending = max_pending.min(DEFAULT_ALIAS_MAX_PENDING);
        Self {
            table: AliasEntryTable::new(max_entries),
            next_seq: 0,
            pending_queue: VecDeque::with_capacity(prealloc_pending),
            outstanding: HashMap::with_capacity(prealloc_pending),
            charges: HashMap::with_capacity(prealloc_pending),
            stats: AliasResolverStats::default(),
            on_resolved: None,
            stopped: false,
        }
    }

    #[inline]
    fn alloc_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    fn try_enqueue(
        &mut self,
        key: AliasKey,
        cfg: &ResolvedConfig,
        missing: bool,
        requester: Option<JobId>,
    ) -> (bool, bool) {
        if self.stopped {
            return (false, false);
        }
        if let Some(existing) = self.outstanding.get_mut(&key) {
            if missing {
                match existing {
                    OutstandingState::Queued {
                        notify_on_settle, ..
                    }
                    | OutstandingState::InFlight {
                        notify_on_settle, ..
                    } => {
                        *notify_on_settle = true;
                    }
                }
            }
            return (true, false);
        }
        let charged_to = requester;
        if let Some(r) = charged_to
            && self.charges.get(&r).copied().unwrap_or(0) >= cfg.max_pending_per_requester
        {
            if missing {
                self.stats.misses_dropped_requester += 1;
            } else {
                self.stats.refreshes_skipped_requester += 1;
            }
            return (false, false);
        }
        if self.outstanding.len() >= cfg.max_pending {
            self.stats.misses_dropped_full += 1;
            return (false, false);
        }
        if let Some(r) = charged_to {
            *self.charges.entry(r).or_insert(0) += 1;
        }
        self.outstanding.insert(
            key.clone(),
            OutstandingState::Queued {
                notify_on_settle: missing,
                charged_to,
            },
        );
        self.pending_queue.push_back(key);
        self.stats.misses_enqueued += 1;
        (true, true)
    }

    fn release_charge(&mut self, state: Option<OutstandingState>) {
        let (Some(OutstandingState::Queued { charged_to, .. })
        | Some(OutstandingState::InFlight { charged_to, .. })) = state
        else {
            return;
        };
        let Some(requester) = charged_to else {
            return;
        };
        if let Some(n) = self.charges.get_mut(&requester) {
            *n -= 1;
            if *n == 0 {
                self.charges.remove(&requester);
            }
        }
    }

    fn store_entry(&mut self, key: AliasKey, state: EntryState, max_entries: usize) -> bool {
        let (stored, evicted) = self.table.store(key, state, max_entries);
        if evicted {
            self.stats.evictions += 1;
        }
        stored
    }
}

struct Shared {
    config: ResolvedConfig,
    fetcher: Arc<dyn AliasFetch>,
    clock: Arc<dyn MonotonicClock>,
    inner: Mutex<Inner>,
    cvar: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn worker_loop(self: Arc<Self>) {
        loop {
            let key = {
                let mut inner = self.lock();
                while !inner.stopped && inner.pending_queue.is_empty() {
                    inner = self.cvar.wait(inner).unwrap_or_else(|e| e.into_inner());
                }
                if inner.stopped {
                    return;
                }
                let Some(key) = inner.pending_queue.pop_front() else {
                    continue;
                };
                let (queued_notify, charged_to) = match inner.outstanding.get(&key) {
                    Some(OutstandingState::Queued {
                        notify_on_settle,
                        charged_to,
                    }) => (*notify_on_settle, *charged_to),
                    _ => (true, None),
                };
                let no_positive_entry =
                    !matches!(inner.table.get(&key), Some(EntryState::Positive { .. }));
                let start_seq = inner.next_seq;
                inner.outstanding.insert(
                    key.clone(),
                    OutstandingState::InFlight {
                        start_seq,
                        invalidated: false,
                        notify_on_settle: queued_notify || no_positive_entry,
                        charged_to,
                    },
                );
                key
            };

            // Blocking directory query and clock read run with NO lock held.
            let result = catch_unwind(AssertUnwindSafe(|| self.fetcher.fetch(key.0, &key.1)))
                .unwrap_or_else(|_| Err(AliasFetchError::new("alias fetch panicked")));
            let now = self.clock.now_ms();

            let wake_hook = {
                let mut inner = self.lock();
                let outstanding = inner.outstanding.remove(&key);
                inner.release_charge(outstanding);
                if inner.stopped {
                    return;
                }
                let (start_seq, was_invalidated, notify_on_settle) = match outstanding {
                    Some(OutstandingState::InFlight {
                        start_seq,
                        invalidated,
                        notify_on_settle,
                        ..
                    }) => (start_seq, invalidated, notify_on_settle),
                    _ => (0, false, false),
                };

                let cfg = self.config;
                let mut became_unservable_positive = false;

                if was_invalidated {
                    match result {
                        Ok(Some(_)) => inner.stats.fetches_ok += 1,
                        Ok(None) => inner.stats.fetches_not_found += 1,
                        Err(_) => inner.stats.fetches_failed += 1,
                    }
                } else {
                    match result {
                        Ok(Some(fetched)) => {
                            inner.stats.fetches_ok += 1;
                            let mut reject = false;
                            if let Some(EntryState::Positive {
                                fetched_at_ms,
                                seq: existing_seq,
                                ..
                            }) = inner.table.get(&key)
                            {
                                if *existing_seq > start_seq {
                                    reject = true;
                                } else if now.saturating_sub(*fetched_at_ms) >= cfg.max_stale_ms {
                                    became_unservable_positive = true;
                                }
                            } else {
                                became_unservable_positive = true;
                            }

                            if !reject {
                                let seq = inner.alloc_seq();
                                let stored = inner.store_entry(
                                    key.clone(),
                                    EntryState::Positive {
                                        record: fetched,
                                        fetched_at_ms: now,
                                        retry_after_ms: 0,
                                        seq,
                                    },
                                    cfg.max_entries,
                                );
                                if !stored {
                                    became_unservable_positive = false;
                                }
                            }
                        }
                        Ok(None) => {
                            inner.stats.fetches_not_found += 1;
                            let newer_positive = matches!(
                                inner.table.get(&key),
                                Some(EntryState::Positive { seq, .. }) if *seq > start_seq
                            );
                            if !newer_positive {
                                inner.store_entry(
                                    key.clone(),
                                    EntryState::Negative {
                                        expires_at_ms: now.saturating_add(cfg.negative_ttl_ms),
                                    },
                                    cfg.max_entries,
                                );
                            }
                        }
                        Err(_) => {
                            inner.stats.fetches_failed += 1;
                            if let Some(EntryState::Positive {
                                retry_after_ms,
                                seq,
                                ..
                            }) = inner.table.get_mut(&key)
                            {
                                if *seq <= start_seq {
                                    *retry_after_ms = now.saturating_add(cfg.error_backoff_ms);
                                }
                            } else {
                                inner.store_entry(
                                    key.clone(),
                                    EntryState::Error {
                                        expires_at_ms: now.saturating_add(cfg.error_backoff_ms),
                                    },
                                    cfg.max_entries,
                                );
                            }
                        }
                    }
                }

                if notify_on_settle || became_unservable_positive {
                    inner.on_resolved.clone()
                } else {
                    None
                }
            };

            if let Some(hook) = wake_hook {
                let _ = catch_unwind(AssertUnwindSafe(|| hook(key.0, &key.1)));
            }
        }
    }
}

/// Non-blocking [`AliasDirectory`] backed by background resolver threads.
///
/// Keyed by `(network_id, normalized_alias)` with strict tenant ownership checking on every
/// positive cache hit so an alias owned by tenant A never resolves for tenant B.
pub struct ResolvingAliasDirectory {
    shared: Arc<Shared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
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
        let worker_count = config.workers.max(1);
        let resolved_cfg = ResolvedConfig::from_config(config);
        let shared = Arc::new(Shared {
            config: resolved_cfg,
            fetcher,
            clock,
            inner: Mutex::new(Inner::new(
                resolved_cfg.max_pending,
                resolved_cfg.max_entries,
            )),
            cvar: Condvar::new(),
        });

        let mut threads = Vec::with_capacity(worker_count);
        for idx in 0..worker_count {
            let shared_clone = Arc::clone(&shared);
            let handle = thread::Builder::new()
                .name(format!("alias-resolver-{idx}"))
                .spawn(move || shared_clone.worker_loop())
                .expect("spawn alias resolver thread");
            threads.push(handle);
        }

        Self {
            shared,
            threads: Mutex::new(threads),
        }
    }

    /// Non-blocking alias lookup returning [`AliasAnswer::Found`], [`AliasAnswer::Pending`],
    /// or [`AliasAnswer::Absent`].
    pub fn resolve_alias_or_pending(
        &self,
        tenant_id: TenantId,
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
        tenant_id: TenantId,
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
        let now = self.shared.clock.now_ms();
        let cfg = self.shared.config;
        let mut inner = self.shared.lock();
        let seq = inner.alloc_seq();
        inner.store_entry(
            (network_id, normalized),
            EntryState::Positive {
                record,
                fetched_at_ms: now,
                retry_after_ms: 0,
                seq,
            },
            cfg.max_entries,
        )
    }

    /// Forget any cached entry, negative result, or error mark for `(network_id, alias)`.
    ///
    /// Returns `true` if an entry was present and removed. If a fetch for the key is currently in
    /// flight, its response will be discarded when it returns.
    pub fn invalidate(&self, network_id: u64, alias: &str) -> bool {
        let Ok(normalized) = normalize_and_validate_alias(alias) else {
            return false;
        };
        let key = (network_id, normalized);
        let mut inner = self.shared.lock();
        let removed = inner.table.remove(&key);
        if let Some(OutstandingState::InFlight { invalidated, .. }) =
            inner.outstanding.get_mut(&key)
        {
            *invalidated = true;
        }
        removed
    }

    /// Register a wake hook called from a resolver thread, with no lock held (panics caught),
    /// whenever a fetch settles for a key that had no servable entry when the fetch started
    /// (or for which a caller observed [`AliasAnswer::Pending`] while it ran).
    ///
    /// Replacing an existing hook drops the old hook after releasing the internal lock.
    /// A hook must not hold a strong reference (`Arc`) to the directory — capture a
    /// [`std::sync::Weak`] instead — or [`Drop`] will never run.
    #[allow(clippy::type_complexity)]
    pub fn set_on_resolved(&self, hook: Box<dyn Fn(u64, &str) + Send + Sync>) {
        let hook: WakeHook = Arc::from(hook);
        let old_hook = {
            let mut inner = self.shared.lock();
            if inner.stopped {
                Some(hook)
            } else {
                inner.on_resolved.replace(hook)
            }
        };
        drop(old_hook);
    }

    /// Return a consistent snapshot of resolver counters and current table/queue occupancy.
    pub fn stats(&self) -> AliasResolverStats {
        let inner = self.shared.lock();
        let mut snap = inner.stats;
        snap.entries = inner.table.len();
        snap.pending = inner.outstanding.len();
        snap.requesters_charged = inner.charges.len();
        snap
    }

    /// Stop all resolver threads promptly and join them.
    ///
    /// Queued keys that have not started fetching are discarded immediately. Any fetch already in
    /// flight finishes on the fetcher's own terms and its result is discarded. Any installed
    /// `on_resolved` hook is removed under the lock and dropped after releasing it. Idempotent.
    pub fn stop(&self) {
        let old_hook = {
            let mut inner = self.shared.lock();
            inner.stopped = true;
            while let Some(key) = inner.pending_queue.pop_front() {
                if matches!(
                    inner.outstanding.get(&key),
                    Some(OutstandingState::Queued { .. })
                ) {
                    let dropped = inner.outstanding.remove(&key);
                    inner.release_charge(dropped);
                }
            }
            inner.on_resolved.take()
        };
        self.shared.cvar.notify_all();

        let current_id = thread::current().id();
        {
            let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
            for handle in threads.drain(..) {
                if handle.thread().id() != current_id {
                    let _ = handle.join();
                }
            }
        }
        drop(old_hook);
    }

    fn answer(
        &self,
        tenant_id: TenantId,
        _environment_id: u32,
        network_id: u64,
        alias: &str,
        requester: Option<JobId>,
    ) -> AliasAnswer {
        let Ok(normalized) = normalize_and_validate_alias(alias) else {
            return AliasAnswer::Absent;
        };
        let key = (network_id, normalized);
        let now = self.shared.clock.now_ms();
        let cfg = self.shared.config;

        let (answer, notify) = {
            let mut inner = self.shared.lock();
            match inner.table.get(&key).copied() {
                Some(EntryState::Positive {
                    record,
                    fetched_at_ms,
                    retry_after_ms,
                    ..
                }) => {
                    let age = now.saturating_sub(fetched_at_ms);
                    if age < cfg.refresh_after_ms {
                        if record.tenant_id == tenant_id {
                            inner.stats.hits += 1;
                            (AliasAnswer::Found(record.job_id), false)
                        } else {
                            inner.stats.negative_hits += 1;
                            (AliasAnswer::Absent, false)
                        }
                    } else if age < cfg.max_stale_ms {
                        if record.tenant_id == tenant_id {
                            inner.stats.stale_hits += 1;
                            let notify = if now >= retry_after_ms {
                                inner.try_enqueue(key, &cfg, false, requester).1
                            } else {
                                false
                            };
                            (AliasAnswer::Found(record.job_id), notify)
                        } else {
                            inner.stats.negative_hits += 1;
                            (AliasAnswer::Absent, false)
                        }
                    } else if now < retry_after_ms {
                        inner.stats.negative_hits += 1;
                        (AliasAnswer::Absent, false)
                    } else {
                        let (pending, notify) = inner.try_enqueue(key, &cfg, true, requester);
                        let ans = if pending {
                            AliasAnswer::Pending
                        } else {
                            AliasAnswer::Absent
                        };
                        (ans, notify)
                    }
                }
                Some(EntryState::Negative { expires_at_ms })
                | Some(EntryState::Error { expires_at_ms })
                    if now < expires_at_ms =>
                {
                    inner.stats.negative_hits += 1;
                    (AliasAnswer::Absent, false)
                }
                Some(EntryState::Negative { .. }) | Some(EntryState::Error { .. }) | None => {
                    let (pending, notify) = inner.try_enqueue(key, &cfg, true, requester);
                    let ans = if pending {
                        AliasAnswer::Pending
                    } else {
                        AliasAnswer::Absent
                    };
                    (ans, notify)
                }
            }
        };

        if notify {
            self.shared.cvar.notify_one();
        }
        answer
    }
}

impl AliasDirectory for ResolvingAliasDirectory {
    fn resolve_alias(
        &self,
        tenant_id: TenantId,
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
        tenant_id: TenantId,
        environment_id: u32,
        network_id: u64,
        alias: &str,
        requester: JobId,
    ) -> AliasAnswer {
        self.resolve_alias_or_pending_for(tenant_id, environment_id, network_id, alias, requester)
    }
}

impl Drop for ResolvingAliasDirectory {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_http::MAX_JSON_DEPTH;
    use crate::switch::ManualClock;

    struct NullAliasFetch;
    impl AliasFetch for NullAliasFetch {
        fn fetch(
            &self,
            _network_id: u64,
            _alias: &str,
        ) -> Result<Option<AliasRecord>, AliasFetchError> {
            Ok(None)
        }
    }

    fn sample_job() -> JobId {
        JobId::new(3, 42)
    }

    fn valid_alias_json(
        network_id: u64,
        alias: &str,
        tenant_id: TenantId,
        job_id: JobId,
    ) -> String {
        format!(
            r#"{{"network_id":{network_id},"alias":"{alias}","tenant_id":{tenant_id},"job_id":"{job_id}"}}"#
        )
    }

    #[test]
    fn config_validation_and_debug_redaction() {
        let loopback: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let secret = "super-secret-alias-token-12345";
        let cfg = ApiAliasClientConfig::new(loopback).with_bearer_token(secret);
        assert!(cfg.validate().is_ok());

        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains(secret), "bearer token leaked in Debug: {dbg}");
        assert!(
            dbg.contains("<redacted>"),
            "expected redaction marker: {dbg}"
        );

        let client = ApiAliasFetch::new(cfg).unwrap();
        let client_dbg = format!("{client:?}");
        assert!(
            !client_dbg.contains(secret),
            "bearer token leaked in client Debug: {client_dbg}"
        );

        // IPv6 loopback allowed.
        let v6: SocketAddr = "[::1]:8080".parse().unwrap();
        assert!(ApiAliasClientConfig::new(v6).validate().is_ok());

        // Zero timeouts / max_response_bytes rejected.
        let mut bad = ApiAliasClientConfig::new(loopback);
        bad.connect_timeout = Duration::ZERO;
        assert!(bad.validate().is_err());

        let mut bad = ApiAliasClientConfig::new(loopback);
        bad.io_timeout = Duration::ZERO;
        assert!(bad.validate().is_err());

        let mut bad = ApiAliasClientConfig::new(loopback);
        bad.max_response_bytes = 0;
        assert!(bad.validate().is_err());

        // Unspecified / multicast / broadcast / port 0 rejected.
        for addr_str in [
            "127.0.0.1:0",
            "0.0.0.0:8080",
            "[::]:8080",
            "[::ffff:0.0.0.0]:8080",
            "224.0.0.1:8080",
            "[ff02::1]:8080",
            "[::ffff:224.0.0.1]:8080",
            "255.255.255.255:8080",
            "[::ffff:255.255.255.255]:8080",
        ] {
            let addr: SocketAddr = addr_str.parse().unwrap();
            assert!(
                ApiAliasClientConfig::new(addr).validate().is_err(),
                "expected invalid base_addr: {addr_str}"
            );
        }

        // Control chars and empty bearer token rejected without leaking the token.
        for bad_tok in [
            "",
            "tok\r\nX-Inject: 1",
            "tok\nline",
            "tok\0nul",
            "tok\r",
            "tok\ttab",
            "tok\x7fdel",
        ] {
            let err = ApiAliasClientConfig::new(loopback)
                .with_bearer_token(bad_tok)
                .validate()
                .unwrap_err();
            if !bad_tok.is_empty() {
                assert!(
                    !err.message().contains(bad_tok),
                    "error leaked token: {}",
                    err.message()
                );
            }
        }
    }

    #[test]
    fn alias_normalization_validation_and_percent_encoding() {
        assert_eq!(normalize_and_validate_alias("DB-1").unwrap(), "db-1");
        assert_eq!(normalize_and_validate_alias("api.").unwrap(), "api");
        assert_eq!(
            normalize_and_validate_alias(&"a".repeat(63)).unwrap(),
            "a".repeat(63)
        );

        let too_long = "a".repeat(64);
        for (bad, expected_substr) in [
            ("", "empty"),
            (".", "empty"),
            (too_long.as_str(), "63"),
            ("-leading", "start or end"),
            ("trailing-", "start or end"),
            ("a.b", "invalid DNS label"),
            ("a/b", "invalid DNS label"),
            ("a?b=1", "invalid DNS label"),
            ("a&b=1", "invalid DNS label"),
            ("a b", "invalid DNS label"),
            ("a_b", "invalid DNS label"),
            ("db\r\nX: 1", "control"),
            ("db\n", "control"),
            ("db\x7f", "control"),
        ] {
            let err = normalize_and_validate_alias(bad).unwrap_err();
            assert!(
                err.message().contains(expected_substr),
                "for {bad:?} expected error containing {expected_substr:?}, got: {}",
                err.message()
            );
        }

        assert_eq!(percent_encode_query_value("db-1"), "db-1");
        assert_eq!(
            percent_encode_query_value("a b/c?d&e=f%g"),
            "a%20b%2Fc%3Fd%26e%3Df%25g"
        );
    }

    #[test]
    fn parse_alias_record_valid_and_rejects_specific_errors() {
        let job = sample_job();

        // Standard response with all fields.
        let body = valid_alias_json(300, "db", 77, job);
        let rec = parse_alias_record(300, "db", body.as_bytes()).unwrap();
        assert_eq!(
            rec,
            AliasRecord {
                tenant_id: 77,
                job_id: job,
            }
        );

        // Case-insensitive alias match, extra unknown fields ignored, omitted optional `alias`.
        let body_upper = format!(
            r#"{{"network_id":300,"alias":"DB","tenant_id":77,"job_id":"{job}","extra":{{"x":[1,-2,3.5,true,null]}}}}"#
        );
        assert_eq!(
            parse_alias_record(300, "db", body_upper.as_bytes()).unwrap(),
            rec
        );
        let body_no_alias = format!(r#"{{"network_id":300,"tenant_id":77,"job_id":"{job}"}}"#);
        assert_eq!(
            parse_alias_record(300, "db", body_no_alias.as_bytes()).unwrap(),
            rec
        );

        // Mismatched network_id.
        let wrong_net = valid_alias_json(301, "db", 77, job);
        let err = parse_alias_record(300, "db", wrong_net.as_bytes()).unwrap_err();
        assert!(
            err.message()
                .contains("network_id 301 does not match requested 300"),
            "unexpected error: {}",
            err.message()
        );

        // Mismatched alias.
        let wrong_alias = valid_alias_json(300, "cache", 77, job);
        let err = parse_alias_record(300, "db", wrong_alias.as_bytes()).unwrap_err();
        assert!(
            err.message().contains("does not match requested `db`"),
            "unexpected error: {}",
            err.message()
        );

        // Non-string alias field.
        let non_str_alias =
            format!(r#"{{"network_id":300,"alias":123,"tenant_id":77,"job_id":"{job}"}}"#);
        let err = parse_alias_record(300, "db", non_str_alias.as_bytes()).unwrap_err();
        assert!(
            err.message().contains("field `alias` must be a string"),
            "unexpected error: {}",
            err.message()
        );

        // Invalid job_id format.
        let bad_job = r#"{"network_id":300,"alias":"db","tenant_id":77,"job_id":"not-a-job"}"#;
        let err = parse_alias_record(300, "db", bad_job.as_bytes()).unwrap_err();
        assert!(
            err.message().contains("invalid job_id"),
            "unexpected error: {}",
            err.message()
        );

        // Zero sentinel job_id rejected.
        let zero_job = format!(
            r#"{{"network_id":300,"alias":"db","tenant_id":77,"job_id":"{}"}}"#,
            JobId::ZERO
        );
        let err = parse_alias_record(300, "db", zero_job.as_bytes()).unwrap_err();
        assert!(
            err.message().contains("must not be zero"),
            "unexpected error: {}",
            err.message()
        );

        // Duplicate key on otherwise complete valid object.
        let dup_body = format!("{},\"tenant_id\":88}}", body.trim_end_matches('}'));
        let err = parse_alias_record(300, "db", dup_body.as_bytes()).unwrap_err();
        assert!(
            err.message().contains("duplicate key"),
            "unexpected error: {}",
            err.message()
        );

        // Unescaped control char on otherwise complete valid object.
        let ctrl_body = format!("{},\"extra\":\"a\nb\"}}", body.trim_end_matches('}'));
        let err = parse_alias_record(300, "db", ctrl_body.as_bytes()).unwrap_err();
        assert!(
            err.message().contains("control character"),
            "unexpected error: {}",
            err.message()
        );

        // Deep nesting rejected cleanly.
        let deep = format!(
            "{}1{}",
            "[".repeat(MAX_JSON_DEPTH + 10),
            "]".repeat(MAX_JSON_DEPTH + 10)
        );
        let err = parse_alias_record(300, "db", deep.as_bytes()).unwrap_err();
        assert!(
            err.message().contains("nesting depth"),
            "unexpected error: {}",
            err.message()
        );
    }

    #[test]
    fn workers_zero_clamped_to_one_and_stop_is_idempotent() {
        let clock = Arc::new(ManualClock::new(1_000));
        let dir = ResolvingAliasDirectory::with_clock(
            Arc::new(NullAliasFetch),
            AliasResolverConfig {
                workers: 0,
                refresh_after: Duration::from_secs(120),
                max_stale: Duration::from_secs(30),
                ..AliasResolverConfig::default()
            },
            clock,
        );
        assert_eq!(dir.threads.lock().unwrap().len(), 1);
        assert_eq!(
            dir.shared.config.refresh_after_ms,
            dir.shared.config.max_stale_ms
        );
        dir.stop();
        dir.stop();
        assert_eq!(dir.threads.lock().unwrap().len(), 0);
        assert_eq!(dir.resolve_alias(1, 0, 10, "db"), None);
        assert_eq!(dir.stats().misses_enqueued, 0);
    }

    #[test]
    fn alias_entry_table_slab_and_list_invariants() {
        use std::collections::HashSet;

        fn assert_invariants(table: &AliasEntryTable, max_entries: usize) {
            assert!(table.index.len() <= max_entries);
            assert!(table.slots.len() <= max_entries);
            assert_eq!(table.index.len() + table.free_list.len(), table.slots.len());

            let mut free_seen = HashSet::new();
            for &idx in &table.free_list {
                assert!(idx < table.slots.len());
                assert!(table.slots[idx].is_none());
                assert!(free_seen.insert(idx), "duplicate free_list index {idx}");
            }

            for (key, &idx) in &table.index {
                let node = table.slots[idx].as_ref().expect("indexed slot occupied");
                assert_eq!(&node.key, key);
                assert!(!free_seen.contains(&idx));
            }

            let mut visited = HashSet::new();
            for (kind, ends) in [
                (ListKind::Marks, table.marks),
                (ListKind::Positives, table.positives),
            ] {
                assert_eq!(ends.head.is_some(), ends.tail.is_some());
                let mut prev = None;
                let mut cur = ends.head;
                while let Some(idx) = cur {
                    assert!(visited.insert(idx), "cycle or duplicate node {idx}");
                    let node = table.slots[idx].as_ref().expect("linked slot occupied");
                    assert_eq!(node.state.list_kind(), kind);
                    assert_eq!(node.prev, prev);
                    assert_eq!(table.index.get(&node.key), Some(&idx));
                    prev = Some(idx);
                    cur = node.next;
                }
                assert_eq!(prev, ends.tail);
            }
            assert_eq!(visited.len(), table.index.len());
        }

        let pos = |seq: u64| EntryState::Positive {
            record: AliasRecord {
                tenant_id: 1,
                job_id: JobId::new(1, seq),
            },
            fetched_at_ms: 1_000,
            retry_after_ms: 0,
            seq,
        };
        let neg = EntryState::Negative {
            expires_at_ms: 2_000,
        };
        let err = EntryState::Error {
            expires_at_ms: 1_500,
        };

        let cap = 4;
        let mut table = AliasEntryTable::new(cap);
        assert_invariants(&table, cap);

        assert_eq!(table.store((1, "a".into()), pos(1), cap), (true, false));
        assert_eq!(table.store((1, "b".into()), neg, cap), (true, false));
        assert_eq!(table.store((1, "c".into()), pos(3), cap), (true, false));
        assert_eq!(table.store((1, "d".into()), err, cap), (true, false));
        assert_invariants(&table, cap);

        // Overwrite existing positive never evicts.
        for s in 10..20 {
            assert_eq!(table.store((1, "a".into()), pos(s), cap), (true, false));
            assert_invariants(&table, cap);
        }
        assert_eq!(table.slots.len(), 4);

        // New store when full evicts oldest mark ("b").
        assert_eq!(table.store((1, "e".into()), pos(5), cap), (true, true));
        assert!(table.get(&(1, "b".into())).is_none());
        assert_invariants(&table, cap);

        // Transition mark ("d") -> positive, then positive ("c") -> mark.
        assert_eq!(table.store((1, "d".into()), pos(4), cap), (true, false));
        assert!(table.marks.head.is_none());
        assert_invariants(&table, cap);

        assert_eq!(table.store((1, "c".into()), neg, cap), (true, false));
        assert_invariants(&table, cap);

        assert!(table.remove(&(1, "c".into())));
        assert!(!table.remove(&(1, "c".into())));
        assert_invariants(&table, cap);
    }

    #[test]
    fn max_entries_zero_stores_nothing_cleanly() {
        let clock = Arc::new(ManualClock::new(1_000));
        let dir = ResolvingAliasDirectory::with_clock(
            Arc::new(NullAliasFetch),
            AliasResolverConfig {
                max_entries: 0,
                ..AliasResolverConfig::default()
            },
            clock,
        );
        assert!(!dir.insert(
            10,
            "db",
            AliasRecord {
                tenant_id: 1,
                job_id: sample_job(),
            }
        ));
        assert_eq!(dir.stats().entries, 0);
    }

    #[test]
    fn stop_and_replace_drop_hook_off_lock() {
        struct DropChecksUnlocked {
            dir: std::sync::Weak<ResolvingAliasDirectory>,
            _token: Arc<()>,
        }
        impl Drop for DropChecksUnlocked {
            fn drop(&mut self) {
                if let Some(dir) = self.dir.upgrade() {
                    let _ = dir.stats();
                }
            }
        }

        let clock = Arc::new(ManualClock::new(1_000));
        let dir = Arc::new(ResolvingAliasDirectory::with_clock(
            Arc::new(NullAliasFetch),
            AliasResolverConfig::default(),
            clock,
        ));

        let token1 = Arc::new(());
        let guard1 = DropChecksUnlocked {
            dir: Arc::downgrade(&dir),
            _token: Arc::clone(&token1),
        };
        dir.set_on_resolved(Box::new(move |_, _| {
            let _keep = &guard1;
        }));
        assert_eq!(Arc::strong_count(&token1), 2);

        let token2 = Arc::new(());
        let guard2 = DropChecksUnlocked {
            dir: Arc::downgrade(&dir),
            _token: Arc::clone(&token2),
        };
        dir.set_on_resolved(Box::new(move |_, _| {
            let _keep = &guard2;
        }));
        assert_eq!(Arc::strong_count(&token1), 1);
        assert_eq!(Arc::strong_count(&token2), 2);

        dir.stop();
        assert_eq!(Arc::strong_count(&token2), 1);
    }

    #[test]
    fn panicking_fetch_and_panicking_hook_keep_worker_alive() {
        struct PanicOnce {
            calls: Mutex<u32>,
            record: AliasRecord,
        }
        impl AliasFetch for PanicOnce {
            fn fetch(
                &self,
                _network_id: u64,
                _alias: &str,
            ) -> Result<Option<AliasRecord>, AliasFetchError> {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                let first = *calls == 1;
                drop(calls);
                assert!(!first, "first fetch panics");
                Ok(Some(self.record))
            }
        }

        let rec = AliasRecord {
            tenant_id: 7,
            job_id: JobId::new(1, 77),
        };
        let clock = Arc::new(ManualClock::new(1_000));
        let dir = ResolvingAliasDirectory::with_clock(
            Arc::new(PanicOnce {
                calls: Mutex::new(0),
                record: rec,
            }),
            AliasResolverConfig {
                workers: 1,
                ..AliasResolverConfig::default()
            },
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        );

        let (tx, rx) = std::sync::mpsc::channel();
        dir.set_on_resolved(Box::new(move |net, alias| {
            assert_ne!(alias, "panic-hook", "hook panics intentionally");
            let _ = tx.send((net, alias.to_owned()));
        }));

        assert_eq!(
            dir.resolve_alias_or_pending(7, 0, 10, "db"),
            AliasAnswer::Pending
        );
        let woke = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(woke, (10, "db".to_owned()));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while dir.stats().pending != 0 {
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        assert_eq!(dir.stats().fetches_failed, 1);

        // Advance past error backoff and re-query: surviving worker succeeds.
        clock.advance_ms(duration_to_ms(DEFAULT_ALIAS_ERROR_BACKOFF));
        assert_eq!(
            dir.resolve_alias_or_pending(7, 0, 10, "db"),
            AliasAnswer::Pending
        );
        let woke2 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(woke2, (10, "db".to_owned()));
        assert_eq!(
            dir.resolve_alias_or_pending(7, 0, 10, "db"),
            AliasAnswer::Found(rec.job_id)
        );

        // Now trigger panicking hook; worker must survive and still store the entry.
        assert_eq!(
            dir.resolve_alias_or_pending(7, 0, 10, "panic-hook"),
            AliasAnswer::Pending
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !(dir.stats().fetches_ok == 2 && dir.stats().pending == 0) {
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        assert_eq!(
            dir.resolve_alias_or_pending(7, 0, 10, "panic-hook"),
            AliasAnswer::Found(rec.job_id)
        );
    }

    #[test]
    fn invalidate_during_in_flight_fetch_discards_stale_response() {
        struct GatedFetch {
            state: Mutex<(bool, bool)>,
            cvar: Condvar,
            record: AliasRecord,
        }
        impl AliasFetch for GatedFetch {
            fn fetch(
                &self,
                _network_id: u64,
                _alias: &str,
            ) -> Result<Option<AliasRecord>, AliasFetchError> {
                let mut st = self.state.lock().unwrap();
                st.0 = true;
                self.cvar.notify_all();
                while !st.1 {
                    st = self.cvar.wait(st).unwrap();
                }
                Ok(Some(self.record))
            }
        }
        struct ReleaseGateOnDrop(Arc<GatedFetch>);
        impl Drop for ReleaseGateOnDrop {
            fn drop(&mut self) {
                let mut st = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                st.1 = true;
                self.0.cvar.notify_all();
            }
        }

        let gated = Arc::new(GatedFetch {
            state: Mutex::new((false, false)),
            cvar: Condvar::new(),
            record: AliasRecord {
                tenant_id: 1,
                job_id: sample_job(),
            },
        });
        let clock = Arc::new(ManualClock::new(1_000));
        let dir = ResolvingAliasDirectory::with_clock(
            Arc::clone(&gated) as Arc<dyn AliasFetch>,
            AliasResolverConfig::default(),
            clock,
        );
        let release_guard = ReleaseGateOnDrop(Arc::clone(&gated));

        assert_eq!(
            dir.resolve_alias_or_pending(1, 0, 42, "db"),
            AliasAnswer::Pending
        );
        {
            let mut st = gated.state.lock().unwrap();
            while !st.0 {
                st = gated.cvar.wait(st).unwrap();
            }
        }

        assert!(!dir.invalidate(42, "db"));
        drop(release_guard);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while dir.stats().pending != 0 {
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        assert_eq!(dir.stats().fetches_ok, 1);
        assert_eq!(dir.stats().entries, 0);
    }
}
