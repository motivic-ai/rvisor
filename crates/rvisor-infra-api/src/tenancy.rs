//! Multi-tenant registry, salted API key verification, token-bucket rate limiting,
//! and per-tenant / per-tier / per-shard quota enforcement (`rvisor-infra-api` — Package C8).
//!
//! Security & correctness invariants:
//! - API keys are NEVER stored in plaintext; every key is hashed with a unique 128-bit
//!   random salt using pure-Rust FIPS 180-4 SHA-256 (iterated domain-separated rounds)
//!   and verified in constant time.
//! - Rate limits use deterministic fixed-point integer micro-token buckets (`1 token =
//!   1_000_000 µ-tokens`) per `(tenant_id, JobTier)` (plus optional tenant-wide cap),
//!   returning exact `Retry-After` guidance on throttling.
//! - Concurrent-job and memory MiB quotas are tracked per `(shard_id, tenant_id, JobTier)`:
//!   - Small tenants (`TenantQuotaMode::HomeShard`) run all creates on their single home
//!     shard so quota counts are exact at zero cross-shard coordination cost.
//!   - Large tenants (`TenantQuotaMode::SplitAcrossShards`) divide quota evenly across
//!     configured shards (`div_ceil(shard_count)` for bounded overshoot).
//!   - Idempotent retries of the same `RequestId` are NEVER double-charged and NEVER
//!     falsely rejected when the tenant is at its concurrent-job or memory cap.
//!   - Exits committed in shard logs automatically release quota via on-demand shard
//!     reconciliation.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_log::JobQueryStatus;
use rvisor_infra_log::rpc::JobSummary;
use rvisor_protocol::{JobId, JobTier, RequestId, ShardId, TenantId};

use crate::router::{TenantQuotaMode, home_shard};

const KEY_HASH_DOMAIN: &[u8] = b"rvisor-api-key-v1\0";
const TENANT_REQ_ID_DOMAIN: &[u8] = b"rvisor-tenant-req-v1\0";
const KEY_HASH_ROUNDS: usize = 16;
const MICRO_TOKENS_PER_UNIT: u64 = 1_000_000;
/// Maximum retention horizon for cached `known_requests` entries (clamps `u64::MAX` deadlines).
const MAX_KNOWN_REQUEST_TTL_MS: u64 = 24 * 60 * 60 * 1_000;
/// Hard upper bound on `known_requests` entries to prevent unbounded memory growth.
const MAX_KNOWN_REQUESTS: usize = 100_000;

/// Per-tier resource and rate quota configuration (one per [`JobTier`]).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TierQuota {
    /// Maximum concurrent live (non-exited) jobs allowed in this tier.
    pub max_concurrent_jobs: u32,
    /// Maximum sustained create rate per second allowed in this tier.
    pub max_create_rate_per_sec: u32,
    /// Optional explicit token-bucket burst size (defaults to `max_create_rate_per_sec`).
    pub burst_override: Option<u32>,
    /// Maximum total memory (MiB) across live (non-exited) jobs in this tier.
    pub max_memory_mib: u64,
}

impl TierQuota {
    /// Construct a tier quota with burst defaulting to `max_create_rate_per_sec`.
    pub const fn new(
        max_concurrent_jobs: u32,
        max_create_rate_per_sec: u32,
        max_memory_mib: u64,
    ) -> Self {
        Self {
            max_concurrent_jobs,
            max_create_rate_per_sec,
            burst_override: None,
            max_memory_mib,
        }
    }

    /// Set an explicit token-bucket burst size.
    pub const fn with_burst(mut self, burst: u32) -> Self {
        self.burst_override = Some(burst);
        self
    }

    /// Effectively unbounded quota (convenient for testing or admin tenants).
    pub const fn unlimited() -> Self {
        Self {
            max_concurrent_jobs: u32::MAX,
            max_create_rate_per_sec: u32::MAX,
            burst_override: None,
            max_memory_mib: u64::MAX,
        }
    }

    /// Sensible default quota for `JobTier::OnDemand`.
    pub const fn default_on_demand() -> Self {
        Self::new(100, 50, 65_536)
    }

    /// Sensible default quota for `JobTier::Spot`.
    pub const fn default_spot() -> Self {
        Self::new(200, 100, 131_072)
    }

    /// Default quota for `JobTier::Batch`: the same as spot's (interim; whether a promoted batch
    /// job is charged to the spot line is the owner's open question). A waiting batch job counts
    /// against it from acceptance, not from start.
    pub const fn default_batch() -> Self {
        Self::default_spot()
    }

    /// Effective token-bucket burst size.
    pub const fn effective_burst(&self) -> u32 {
        match self.burst_override {
            Some(b) => b,
            None => self.max_create_rate_per_sec,
        }
    }

    /// Effective per-shard concurrent-job cap given `quota_mode` and `shard_count`.
    pub const fn per_shard_max_concurrent_jobs(
        &self,
        quota_mode: TenantQuotaMode,
        shard_count: u16,
    ) -> u32 {
        if self.max_concurrent_jobs == 0 {
            return 0;
        }
        match quota_mode {
            TenantQuotaMode::HomeShard => self.max_concurrent_jobs,
            TenantQuotaMode::SplitAcrossShards => {
                let n = if shard_count == 0 {
                    1
                } else {
                    shard_count as u32
                };
                self.max_concurrent_jobs.div_ceil(n)
            }
        }
    }

    /// Effective per-shard memory MiB cap given `quota_mode` and `shard_count`.
    pub const fn per_shard_max_memory_mib(
        &self,
        quota_mode: TenantQuotaMode,
        shard_count: u16,
    ) -> u64 {
        if self.max_memory_mib == 0 {
            return 0;
        }
        match quota_mode {
            TenantQuotaMode::HomeShard => self.max_memory_mib,
            TenantQuotaMode::SplitAcrossShards => {
                let n = if shard_count == 0 {
                    1
                } else {
                    shard_count as u64
                };
                self.max_memory_mib.div_ceil(n)
            }
        }
    }
}

/// Registered tenant record stored in [`TenantRegistry`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TenantRecord {
    pub tenant_id: TenantId,
    pub name: String,
    pub quota_mode: TenantQuotaMode,
    pub enabled: bool,
    pub on_demand: TierQuota,
    pub spot: TierQuota,
    pub batch: TierQuota,
    /// Optional overall per-tenant create rate limit across all tiers (`(rate_per_sec, burst)`).
    pub global_rate_limit: Option<(u32, u32)>,
    pub created_at_unix_ms: u64,
}

impl TenantRecord {
    /// Construct a new enabled tenant with default quotas.
    pub fn new(tenant_id: TenantId, name: impl Into<String>, quota_mode: TenantQuotaMode) -> Self {
        Self {
            tenant_id,
            name: name.into(),
            quota_mode,
            enabled: true,
            on_demand: TierQuota::default_on_demand(),
            spot: TierQuota::default_spot(),
            batch: TierQuota::default_batch(),
            global_rate_limit: None,
            created_at_unix_ms: now_unix_ms(),
        }
    }

    /// Return the configured [`TierQuota`] for `tier`.
    pub const fn quota_for_tier(&self, tier: JobTier) -> TierQuota {
        match tier {
            JobTier::OnDemand => self.on_demand,
            JobTier::Spot => self.spot,
            JobTier::Batch => self.batch,
        }
    }
}

/// Public non-secret metadata describing a tenant API key.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiKeyMetadata {
    pub key_id: String,
    pub tenant_id: TenantId,
    pub label: String,
    pub revoked: bool,
    pub created_at_unix_ms: u64,
}

/// One-time response returned when issuing a new tenant API key.
///
/// `Debug` redacts `plaintext_key` so secrets never leak into logs or panics.
#[derive(Clone, Eq, PartialEq)]
pub struct IssuedApiKey {
    pub metadata: ApiKeyMetadata,
    pub plaintext_key: String,
}

impl fmt::Debug for IssuedApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedApiKey")
            .field("metadata", &self.metadata)
            .field("plaintext_key", &"<redacted>")
            .finish()
    }
}

/// Internal stored API key entry — holds ONLY a salted SHA-256 hash, never plaintext.
#[derive(Clone)]
struct StoredApiKey {
    metadata: ApiKeyMetadata,
    salt: [u8; 16],
    hash: [u8; 32],
    /// `true` when the key has the structured prefix `rvk_<key_id>.<secret>` enabling O(1) lookup.
    structured_prefix: bool,
}

impl fmt::Debug for StoredApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredApiKey")
            .field("metadata", &self.metadata)
            .field("salt", &"<redacted>")
            .field("hash", &"<redacted>")
            .finish()
    }
}

/// Result of authenticating an incoming request's `Authorization: Bearer <token>` header.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum AuthIdentity {
    /// Legacy single-tenant unauthenticated mode (no `--api-key` and no tenants registered).
    Unauthenticated,
    /// Admin / legacy `--api-key` credential with cross-tenant visibility & tenant admin rights.
    Admin,
    /// Tenant-scoped API key authenticated to a single [`TenantId`].
    Tenant(TenantId),
}

/// Denial returned when a create or resume request violates tenant status, rate limits, or quotas.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum QuotaDenial {
    TenantDisabled {
        tenant_id: TenantId,
    },
    RateLimited {
        tenant_id: TenantId,
        tier: JobTier,
        retry_after_secs: u64,
        retry_after_ms: u64,
    },
    ConcurrentJobsExceeded {
        tenant_id: TenantId,
        shard_id: ShardId,
        tier: JobTier,
        current: u32,
        limit: u32,
    },
    MemoryQuotaExceeded {
        tenant_id: TenantId,
        shard_id: ShardId,
        tier: JobTier,
        current_mib: u64,
        requested_mib: u64,
        limit_mib: u64,
    },
}

/// Errors produced by tenant management operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TenancyError {
    TenantNotFound(TenantId),
    TenantAlreadyExists(TenantId),
    InvalidInput(String),
    RngFailed(String),
}

impl fmt::Display for TenancyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TenantNotFound(id) => write!(f, "tenant {id} not found"),
            Self::TenantAlreadyExists(id) => write!(f, "tenant {id} already exists"),
            Self::InvalidInput(msg) => f.write_str(msg),
            Self::RngFailed(msg) => write!(f, "CSPRNG unavailable: {msg}"),
        }
    }
}

impl std::error::Error for TenancyError {}

/// Live per-shard usage numbers for one `(tenant, tier)`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ShardUsage {
    pub active_jobs: u32,
    pub active_memory_mib: u64,
}

/// Reconciled quota and usage snapshot for one [`JobTier`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TierQuotaUsage {
    pub tier: JobTier,
    pub configured: TierQuota,
    pub per_shard_max_concurrent_jobs: u32,
    pub per_shard_max_memory_mib: u64,
    pub total_active_jobs: u32,
    pub total_active_memory_mib: u64,
    pub per_shard: BTreeMap<ShardId, ShardUsage>,
}

/// Full quota inspection snapshot for a tenant (`GET /v1/tenants/{id}/quotas`, `GET /v1/frontend/quotas`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TenantQuotaSnapshot {
    pub tenant_id: TenantId,
    pub name: String,
    pub quota_mode: TenantQuotaMode,
    pub enabled: bool,
    pub shard_count: u16,
    pub home_shard: Option<ShardId>,
    pub on_demand: TierQuotaUsage,
    pub spot: TierQuotaUsage,
    pub batch: TierQuotaUsage,
}

/// Fixed-point integer micro-token bucket (`1 token = 1_000_000` micro-tokens).
#[derive(Clone, Debug)]
pub(crate) struct TokenBucket {
    rate_per_sec: u32,
    burst: u32,
    tokens_micro: u64,
    last_refill: Instant,
}

impl TokenBucket {
    pub(crate) fn new(rate_per_sec: u32, burst: u32, now: Instant) -> Self {
        let effective_burst = if rate_per_sec == 0 { 0 } else { burst.max(1) };
        Self {
            rate_per_sec,
            burst: effective_burst,
            tokens_micro: u64::from(effective_burst).saturating_mul(MICRO_TOKENS_PER_UNIT),
            last_refill: now,
        }
    }

    fn reconfigure(&mut self, rate_per_sec: u32, burst: u32, now: Instant) {
        let effective_burst = if rate_per_sec == 0 { 0 } else { burst.max(1) };
        if self.rate_per_sec != rate_per_sec || self.burst != effective_burst {
            self.rate_per_sec = rate_per_sec;
            self.burst = effective_burst;
            let max_micro = u64::from(effective_burst).saturating_mul(MICRO_TOKENS_PER_UNIT);
            self.tokens_micro = self.tokens_micro.min(max_micro);
            self.last_refill = now;
        }
    }

    fn refill(&mut self, now: Instant) {
        if self.rate_per_sec == 0 || self.burst == 0 {
            return;
        }
        let elapsed_us = u64::try_from(now.saturating_duration_since(self.last_refill).as_micros())
            .unwrap_or(u64::MAX);
        if elapsed_us == 0 {
            return;
        }
        let max_micro = u64::from(self.burst).saturating_mul(MICRO_TOKENS_PER_UNIT);
        // 1 sec = 1_000_000 us and 1 token = 1_000_000 micro-tokens, so
        // refill_micro = elapsed_us * rate_per_sec is exact without floating point.
        let refill_micro = elapsed_us.saturating_mul(u64::from(self.rate_per_sec));
        self.tokens_micro = self
            .tokens_micro
            .saturating_add(refill_micro)
            .min(max_micro);
        if self.tokens_micro >= max_micro {
            self.last_refill = now;
        } else {
            // Advance by exact whole microseconds credited so sub-us remainders never drift.
            self.last_refill += Duration::from_micros(elapsed_us);
        }
    }

    pub(crate) fn check_available(&mut self, now: Instant) -> Result<(), (u64, u64)> {
        if self.rate_per_sec == 0 || self.burst == 0 {
            return Err((60, 60_000));
        }
        self.refill(now);
        if self.tokens_micro >= MICRO_TOKENS_PER_UNIT {
            Ok(())
        } else {
            let deficit_micro = MICRO_TOKENS_PER_UNIT - self.tokens_micro;
            let wait_us = deficit_micro.div_ceil(u64::from(self.rate_per_sec));
            let retry_after_ms = wait_us.div_ceil(1_000).max(1);
            let retry_after_secs = retry_after_ms.div_ceil(1_000).max(1);
            Err((retry_after_secs, retry_after_ms))
        }
    }

    pub(crate) fn consume(&mut self) {
        self.tokens_micro = self.tokens_micro.saturating_sub(MICRO_TOKENS_PER_UNIT);
    }

    pub(crate) fn try_acquire(&mut self, now: Instant) -> Result<(), (u64, u64)> {
        self.check_available(now)?;
        self.consume();
        Ok(())
    }

    /// Refill up to `now` and return `true` when this bucket is back at full burst capacity
    /// so pruning it loses zero rate-limit state.
    pub(crate) fn is_idle_full(&mut self, now: Instant) -> bool {
        if self.rate_per_sec == 0 || self.burst == 0 {
            return false;
        }
        self.refill(now);
        let max_micro = u64::from(self.burst).saturating_mul(MICRO_TOKENS_PER_UNIT);
        self.tokens_micro >= max_micro
    }
}

#[derive(Copy, Clone, Debug)]
struct LiveJobCharge {
    tenant_id: TenantId,
    shard_id: ShardId,
    tier: JobTier,
    memory_mib: u64,
    /// Monotonic commit generation when this live job charge was recorded (ABA guard for B8).
    commit_gen: u64,
}

#[derive(Copy, Clone, Debug)]
struct KnownRequestEntry {
    job_id: JobId,
    deadline_unix_ms: u64,
    inserted_seq: u64,
}

#[derive(Copy, Clone, Debug)]
struct PendingReservation {
    tenant_id: TenantId,
    shard_id: ShardId,
    request_id: RequestId,
    tier: JobTier,
    memory_mib: u64,
}

#[derive(Default)]
struct QuotaAccountingState {
    /// Monotonic generation bumped on every committed live job charge so concurrent stale
    /// shard snapshots in `reconcile_shard` never evict freshly committed jobs (B8).
    commit_gen: u64,
    /// Monotonic sequence for bounded LRU-like eviction of `known_requests` (M5).
    known_req_seq: u64,
    /// Shards that have been reconciled at least once after API cold start (M5).
    reconciled_shards: HashSet<ShardId>,
    /// Live (non-exited) jobs known to be charged against tenant quotas.
    tracked_live: HashMap<JobId, LiveJobCharge>,
    /// In-flight speculative reservations preventing concurrent TOCTOU overshoot.
    pending: HashMap<u64, PendingReservation>,
    /// In-flight `(shard_id, tenant_id, request_id)` refcounts so concurrent retries of an
    /// in-flight request are not falsely rejected with `403 quota_exceeded` (M5).
    pending_requests: HashMap<(ShardId, TenantId, RequestId), usize>,
    /// Seen `(shard_id, tenant_id, request_id)` entries so idempotent retries are
    /// never double-charged or rejected when the tenant is at its quota cap.
    known_requests: HashMap<(ShardId, TenantId, RequestId), KnownRequestEntry>,
}

impl QuotaAccountingState {
    fn shard_usage(&self, shard_id: ShardId, tenant_id: TenantId, tier: JobTier) -> (u32, u64) {
        let mut jobs = 0u32;
        let mut mem = 0u64;
        for c in self.tracked_live.values() {
            if c.shard_id == shard_id && c.tenant_id == tenant_id && c.tier == tier {
                jobs = jobs.saturating_add(1);
                mem = mem.saturating_add(c.memory_mib);
            }
        }
        for p in self.pending.values() {
            if p.shard_id == shard_id && p.tenant_id == tenant_id && p.tier == tier {
                jobs = jobs.saturating_add(1);
                mem = mem.saturating_add(p.memory_mib);
            }
        }
        (jobs, mem)
    }

    fn is_known_or_inflight(
        &self,
        shard_id: ShardId,
        tenant_id: TenantId,
        request_id: RequestId,
        now_unix_ms: u64,
    ) -> bool {
        let key = (shard_id, tenant_id, request_id);
        if self.pending_requests.contains_key(&key) {
            return true;
        }
        self.known_requests
            .get(&key)
            .is_some_and(|e| e.deadline_unix_ms >= now_unix_ms && !e.job_id.is_zero())
    }

    fn insert_known_request(
        &mut self,
        shard_id: ShardId,
        tenant_id: TenantId,
        request_id: RequestId,
        job_id: JobId,
        raw_deadline_unix_ms: u64,
        now_unix_ms: u64,
    ) {
        let bounded_deadline =
            raw_deadline_unix_ms.min(now_unix_ms.saturating_add(MAX_KNOWN_REQUEST_TTL_MS));
        self.known_req_seq = self.known_req_seq.saturating_add(1);
        let seq = self.known_req_seq;
        self.known_requests.insert(
            (shard_id, tenant_id, request_id),
            KnownRequestEntry {
                job_id,
                deadline_unix_ms: bounded_deadline,
                inserted_seq: seq,
            },
        );
        self.enforce_known_requests_cap(now_unix_ms);
    }

    fn remove_pending_reservation(&mut self, reservation_id: u64) {
        if let Some(p) = self.pending.remove(&reservation_id) {
            let key = (p.shard_id, p.tenant_id, p.request_id);
            if let Some(count) = self.pending_requests.get_mut(&key) {
                if *count <= 1 {
                    self.pending_requests.remove(&key);
                } else {
                    *count -= 1;
                }
            }
        }
    }

    fn enforce_known_requests_cap(&mut self, now_unix_ms: u64) {
        if self.known_requests.len() > 4096 {
            self.known_requests
                .retain(|_, v| v.deadline_unix_ms >= now_unix_ms);
        }
        if self.known_requests.len() > MAX_KNOWN_REQUESTS {
            // Evict oldest ~10% of entries deterministically by `inserted_seq`.
            let target_evict = (self.known_requests.len() - MAX_KNOWN_REQUESTS)
                .saturating_add(MAX_KNOWN_REQUESTS / 10);
            let mut seqs: Vec<u64> = self
                .known_requests
                .values()
                .map(|e| e.inserted_seq)
                .collect();
            let nth = target_evict.min(seqs.len().saturating_sub(1));
            let (_, cutoff, _) = seqs.select_nth_unstable(nth);
            let cutoff_seq = *cutoff;
            self.known_requests
                .retain(|_, v| v.inserted_seq > cutoff_seq);
        }
    }
}

/// RAII quota reservation guard returned by [`TenantRegistry::try_reserve_create`].
///
/// Calling [`QuotaReservation::commit`] promotes the speculative charge into a live job
/// entry (or drops it cleanly when `deduplicated == true`). Dropping without committing
/// automatically releases the speculative reservation on RPC failure.
pub struct QuotaReservation {
    inner: Option<ActiveReservation>,
}

struct ActiveReservation {
    accounting: Arc<Mutex<QuotaAccountingState>>,
    reservation_id: u64,
    tenant_id: TenantId,
    shard_id: ShardId,
    request_id: RequestId,
    tier: JobTier,
    memory_mib: u64,
    deadline_unix_ms: u64,
    now_unix_ms: u64,
}

impl QuotaReservation {
    /// Construct a no-op reservation (for unmonitored legacy requests or cached idempotent hits).
    pub(crate) fn noop() -> Self {
        Self { inner: None }
    }

    /// The create behind this reservation passed the rate limit and the quota.
    pub fn is_charged(&self) -> bool {
        self.inner.is_some()
    }

    /// Commit the reservation after the shard log accepted the request.
    ///
    /// If `deduplicated` is `true`, no new live charge is recorded so idempotent retries
    /// are never double-counted.
    pub fn commit(mut self, job_id: JobId, deduplicated: bool) {
        if let Some(active) = self.inner.take() {
            let mut guard = active.accounting.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove_pending_reservation(active.reservation_id);
            guard.insert_known_request(
                active.shard_id,
                active.tenant_id,
                active.request_id,
                job_id,
                active.deadline_unix_ms,
                active.now_unix_ms,
            );
            if !deduplicated {
                guard.commit_gen = guard.commit_gen.saturating_add(1);
                let commit_gen = guard.commit_gen;
                guard.tracked_live.insert(
                    job_id,
                    LiveJobCharge {
                        tenant_id: active.tenant_id,
                        shard_id: active.shard_id,
                        tier: active.tier,
                        memory_mib: active.memory_mib,
                        commit_gen,
                    },
                );
            }
        }
    }
}

impl Drop for QuotaReservation {
    fn drop(&mut self) {
        if let Some(active) = self.inner.take() {
            let mut guard = active.accounting.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove_pending_reservation(active.reservation_id);
        }
    }
}

struct RegistryData {
    tenants: BTreeMap<TenantId, TenantRecord>,
    /// Structured keys (`rvk_<key_id>.<secret>`) indexed by `key_id` for O(1) lookup.
    structured_keys: HashMap<String, StoredApiKey>,
    /// Caller-provided custom keys (arbitrary strings), stored strictly as salted hashes.
    custom_keys: Vec<StoredApiKey>,
}

struct RateLimiterState {
    per_tier: HashMap<(TenantId, JobTier), TokenBucket>,
    per_tenant: HashMap<TenantId, TokenBucket>,
}

/// Thread-safe multi-tenant registry managing tenant definitions, salted API keys,
/// per-tenant token-bucket rate limiters, and per-shard/per-tier live quotas.
#[derive(Clone)]
pub struct TenantRegistry {
    data: Arc<RwLock<RegistryData>>,
    rate_limiters: Arc<Mutex<RateLimiterState>>,
    accounting: Arc<Mutex<QuotaAccountingState>>,
    next_reservation_id: Arc<AtomicU64>,
    next_key_seq: Arc<AtomicU64>,
}

impl Default for TenantRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for TenantRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.data.read().map(|d| d.tenants.len()).unwrap_or(0);
        f.debug_struct("TenantRegistry")
            .field("tenant_count", &count)
            .finish()
    }
}

impl TenantRegistry {
    /// Construct an empty tenant registry.
    pub fn new() -> Self {
        Self {
            data: Arc::new(RwLock::new(RegistryData {
                tenants: BTreeMap::new(),
                structured_keys: HashMap::new(),
                custom_keys: Vec::new(),
            })),
            rate_limiters: Arc::new(Mutex::new(RateLimiterState {
                per_tier: HashMap::new(),
                per_tenant: HashMap::new(),
            })),
            accounting: Arc::new(Mutex::new(QuotaAccountingState::default())),
            next_reservation_id: Arc::new(AtomicU64::new(1)),
            next_key_seq: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Returns `true` if at least one tenant or tenant API key is registered.
    pub fn has_tenants(&self) -> bool {
        let guard = self.data.read().unwrap_or_else(|e| e.into_inner());
        !guard.tenants.is_empty()
            || !guard.structured_keys.is_empty()
            || !guard.custom_keys.is_empty()
    }

    /// Create a new tenant record (fails if `tenant_id` already exists).
    pub fn create_tenant(&self, record: TenantRecord) -> Result<TenantRecord, TenancyError> {
        if record.tenant_id == 0 {
            return Err(TenancyError::InvalidInput(
                "tenant_id must be non-zero".to_owned(),
            ));
        }
        if record.name.trim().is_empty() {
            return Err(TenancyError::InvalidInput(
                "tenant name must not be empty".to_owned(),
            ));
        }

        let mut guard = self.data.write().unwrap_or_else(|e| e.into_inner());
        if guard.tenants.contains_key(&record.tenant_id) {
            return Err(TenancyError::TenantAlreadyExists(record.tenant_id));
        }
        guard.tenants.insert(record.tenant_id, record.clone());
        drop(guard);

        self.sync_rate_limiters(&record);
        Ok(record)
    }

    /// Insert or update a tenant record (convenient for programmatic setup & admin updates).
    pub fn upsert_tenant(&self, record: TenantRecord) -> Result<TenantRecord, TenancyError> {
        if record.tenant_id == 0 {
            return Err(TenancyError::InvalidInput(
                "tenant_id must be non-zero".to_owned(),
            ));
        }
        if record.name.trim().is_empty() {
            return Err(TenancyError::InvalidInput(
                "tenant name must not be empty".to_owned(),
            ));
        }

        {
            let mut guard = self.data.write().unwrap_or_else(|e| e.into_inner());
            guard.tenants.insert(record.tenant_id, record.clone());
        }
        self.sync_rate_limiters(&record);
        Ok(record)
    }

    fn sync_rate_limiters(&self, record: &TenantRecord) {
        let now = Instant::now();
        let mut rl = self.rate_limiters.lock().unwrap_or_else(|e| e.into_inner());
        for (tier, quota) in [
            (JobTier::OnDemand, record.on_demand),
            (JobTier::Spot, record.spot),
            (JobTier::Batch, record.batch),
        ] {
            let burst = quota.effective_burst();
            rl.per_tier
                .entry((record.tenant_id, tier))
                .and_modify(|b| b.reconfigure(quota.max_create_rate_per_sec, burst, now))
                .or_insert_with(|| TokenBucket::new(quota.max_create_rate_per_sec, burst, now));
        }
        match record.global_rate_limit {
            Some((rate, burst)) => {
                rl.per_tenant
                    .entry(record.tenant_id)
                    .and_modify(|b| b.reconfigure(rate, burst, now))
                    .or_insert_with(|| TokenBucket::new(rate, burst, now));
            }
            None => {
                rl.per_tenant.remove(&record.tenant_id);
            }
        }
    }

    /// Fetch a tenant record by ID.
    pub fn get_tenant(&self, tenant_id: TenantId) -> Option<TenantRecord> {
        let guard = self.data.read().unwrap_or_else(|e| e.into_inner());
        guard.tenants.get(&tenant_id).cloned()
    }

    /// Return all registered tenant records sorted by `tenant_id`.
    pub fn list_tenants(&self) -> Vec<TenantRecord> {
        let guard = self.data.read().unwrap_or_else(|e| e.into_inner());
        guard.tenants.values().cloned().collect()
    }

    /// Return the configured [`TenantQuotaMode`] for `tenant_id` (defaults to `HomeShard`
    /// for unregistered tenants).
    pub fn quota_mode_for(&self, tenant_id: TenantId) -> TenantQuotaMode {
        let guard = self.data.read().unwrap_or_else(|e| e.into_inner());
        guard
            .tenants
            .get(&tenant_id)
            .map_or(TenantQuotaMode::HomeShard, |t| t.quota_mode)
    }

    /// Validate caller-supplied API key formatting before persisting a tenant or key.
    pub fn validate_api_key_format(raw: &str) -> Result<&str, TenancyError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
            return Err(TenancyError::InvalidInput(
                "API key must be non-empty and contain no whitespace".to_owned(),
            ));
        }
        Ok(trimmed)
    }

    /// Generate and store a new random structured API key (`rvk_<key_id>.<secret>`) for `tenant_id`.
    ///
    /// Only the salted SHA-256 hash is retained; the plaintext key is returned once in [`IssuedApiKey`].
    pub fn issue_api_key(
        &self,
        tenant_id: TenantId,
        label: impl Into<String>,
    ) -> Result<IssuedApiKey, TenancyError> {
        let seq = self.next_key_seq.fetch_add(1, Ordering::Relaxed);
        let mut id_rand = [0u8; 4];
        fill_random_bytes(&mut id_rand).map_err(TenancyError::RngFailed)?;
        let key_id = format!("k{seq}_{}", encode_hex(&id_rand));
        let mut secret_bytes = [0u8; 24];
        fill_random_bytes(&mut secret_bytes).map_err(TenancyError::RngFailed)?;
        let plaintext_key = format!("rvk_{key_id}.{}", encode_hex(&secret_bytes));
        self.store_api_key_internal(tenant_id, key_id, label.into(), plaintext_key, true)
    }

    /// Store a caller-supplied API key for `tenant_id` as a salted SHA-256 hash.
    ///
    /// Plaintext is immediately hashed with a fresh 128-bit salt and never stored.
    pub fn register_api_key(
        &self,
        tenant_id: TenantId,
        label: impl Into<String>,
        plaintext_key: impl Into<String>,
    ) -> Result<IssuedApiKey, TenancyError> {
        let key = plaintext_key.into();
        let trimmed = Self::validate_api_key_format(&key)?;
        let seq = self.next_key_seq.fetch_add(1, Ordering::Relaxed);
        let key_id = format!("k{seq}");
        // Always place caller-supplied keys in `custom_keys` so structured-prefix lookups
        // can never shadow a custom key starting with `rvk_`.
        self.store_api_key_internal(tenant_id, key_id, label.into(), trimmed.to_owned(), false)
    }

    fn store_api_key_internal(
        &self,
        tenant_id: TenantId,
        key_id: String,
        label: String,
        plaintext_key: String,
        structured_prefix: bool,
    ) -> Result<IssuedApiKey, TenancyError> {
        let mut salt = [0u8; 16];
        fill_random_bytes(&mut salt).map_err(TenancyError::RngFailed)?;
        let hash = salted_key_hash(&salt, plaintext_key.as_bytes());
        let metadata = ApiKeyMetadata {
            key_id: key_id.clone(),
            tenant_id,
            label,
            revoked: false,
            created_at_unix_ms: now_unix_ms(),
        };
        let stored = StoredApiKey {
            metadata: metadata.clone(),
            salt,
            hash,
            structured_prefix,
        };

        let mut guard = self.data.write().unwrap_or_else(|e| e.into_inner());
        if !guard.tenants.contains_key(&tenant_id) {
            return Err(TenancyError::TenantNotFound(tenant_id));
        }
        if structured_prefix {
            guard.structured_keys.insert(key_id, stored);
        } else {
            guard.custom_keys.push(stored);
        }

        Ok(IssuedApiKey {
            metadata,
            plaintext_key,
        })
    }

    /// List non-secret API key metadata for `tenant_id`.
    pub fn list_api_keys(&self, tenant_id: TenantId) -> Result<Vec<ApiKeyMetadata>, TenancyError> {
        let guard = self.data.read().unwrap_or_else(|e| e.into_inner());
        if !guard.tenants.contains_key(&tenant_id) {
            return Err(TenancyError::TenantNotFound(tenant_id));
        }
        let mut out: Vec<ApiKeyMetadata> = guard
            .structured_keys
            .values()
            .chain(guard.custom_keys.iter())
            .filter(|k| k.metadata.tenant_id == tenant_id)
            .map(|k| k.metadata.clone())
            .collect();
        out.sort_by(|a, b| a.key_id.cmp(&b.key_id));
        Ok(out)
    }

    /// Revoke an API key by `key_id` belonging to `tenant_id`.
    pub fn revoke_api_key(&self, tenant_id: TenantId, key_id: &str) -> Result<bool, TenancyError> {
        let mut guard = self.data.write().unwrap_or_else(|e| e.into_inner());
        if !guard.tenants.contains_key(&tenant_id) {
            return Err(TenancyError::TenantNotFound(tenant_id));
        }
        if let Some(entry) = guard.structured_keys.get_mut(key_id)
            && entry.metadata.tenant_id == tenant_id
        {
            entry.metadata.revoked = true;
            return Ok(true);
        }
        for entry in &mut guard.custom_keys {
            if entry.metadata.tenant_id == tenant_id && entry.metadata.key_id == key_id {
                entry.metadata.revoked = true;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Verify a bearer token against stored salted SHA-256 tenant API keys in constant time.
    ///
    /// Returns `Some(tenant_id)` if the key is valid and not revoked (even if the tenant is
    /// disabled — caller checks `enabled` separately to return `403` vs `401`).
    pub fn authenticate_token(&self, token: &str) -> Option<TenantId> {
        if token.is_empty() {
            return None;
        }
        let guard = self.data.read().unwrap_or_else(|e| e.into_inner());

        // Fast O(1) constant-time verification for structured `rvk_<key_id>.<secret>` tokens.
        // Fall through to `custom_keys` on miss so custom keys starting with `rvk_` are never shadowed.
        if let Some(key_id) = parse_structured_key_id(token)
            && let Some(entry) = guard.structured_keys.get(key_id)
            && entry.structured_prefix
            && !entry.metadata.revoked
        {
            let computed = salted_key_hash(&entry.salt, token.as_bytes());
            if constant_time_eq(&computed, &entry.hash) {
                return Some(entry.metadata.tenant_id);
            }
        }

        // Constant-time scan over custom keys (evaluates every active key to minimize timing signal).
        let mut matched: Option<TenantId> = None;
        for entry in &guard.custom_keys {
            if entry.metadata.revoked {
                continue;
            }
            let computed = salted_key_hash(&entry.salt, token.as_bytes());
            if constant_time_eq(&computed, &entry.hash) {
                matched = Some(entry.metadata.tenant_id);
            }
        }
        matched
    }

    /// Capture the current monotonic quota commit generation BEFORE fetching a shard's
    /// job snapshot so [`Self::reconcile_shard_with_gen`] cannot evict jobs committed
    /// concurrently after the snapshot was taken (ABA guard).
    pub fn current_commit_gen(&self) -> u64 {
        self.accounting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .commit_gen
    }

    /// Reconcile live jobs on `shard_id` against a shard snapshot captured at `snapshot_gen`.
    ///
    /// Automatically releases quota for any tracked job committed at or before `snapshot_gen`
    /// that transitioned to `JobState::Exited`, preserves any job committed concurrently after
    /// `snapshot_gen` (preventing stale-snapshot ABA quota loss), and imports any pre-existing
    /// live jobs not yet tracked in memory.
    pub fn reconcile_shard_with_gen<F>(
        &self,
        shard_id: ShardId,
        summaries: &[JobSummary],
        snapshot_gen: u64,
        now_unix_ms: u64,
        mut query_job: F,
    ) where
        F: FnMut(JobId) -> Option<JobQueryStatus>,
    {
        let live_ids: HashSet<JobId> = summaries
            .iter()
            .filter(|s| s.state.is_live())
            .map(|s| s.job_id)
            .collect();

        // Identify untracked live jobs belonging to registered tenants without holding the lock across RPCs.
        let registered_tenants: HashSet<TenantId> = {
            let guard = self.data.read().unwrap_or_else(|e| e.into_inner());
            guard.tenants.keys().copied().collect()
        };

        let missing_live: Vec<JobSummary> = {
            let guard = self.accounting.lock().unwrap_or_else(|e| e.into_inner());
            summaries
                .iter()
                .filter(|s| {
                    s.state.is_live()
                        && registered_tenants.contains(&s.tenant_id)
                        && !guard.tracked_live.contains_key(&s.job_id)
                })
                .cloned()
                .collect()
        };

        struct ReconciledJob {
            job_id: JobId,
            charge: LiveJobCharge,
            req_info: Option<(RequestId, u64)>,
        }

        let mut fetched_details: Vec<ReconciledJob> = Vec::with_capacity(missing_live.len());
        for summary in missing_live {
            match query_job(summary.job_id) {
                Some(status) if status.found && status.state.is_live() => {
                    let (tier, memory_mib, req_info) = match status.create_request {
                        Some(cr) => (
                            cr.flags.tier().unwrap_or(JobTier::OnDemand),
                            u64::from(cr.memory_mib),
                            Some((cr.request_id, cr.deadline_unix_ms)),
                        ),
                        None => (JobTier::OnDemand, 0, None),
                    };
                    fetched_details.push(ReconciledJob {
                        job_id: summary.job_id,
                        charge: LiveJobCharge {
                            tenant_id: summary.tenant_id,
                            shard_id,
                            tier,
                            memory_mib,
                            commit_gen: snapshot_gen,
                        },
                        req_info,
                    });
                }
                Some(_) => {
                    // Authoritatively found exited or missing; do not import.
                }
                None => {
                    // Secondary detail lookup unavailable; conservatively still count the live job
                    // against concurrent-job quota so cold-start reconciliation fails closed.
                    fetched_details.push(ReconciledJob {
                        job_id: summary.job_id,
                        charge: LiveJobCharge {
                            tenant_id: summary.tenant_id,
                            shard_id,
                            tier: JobTier::OnDemand,
                            memory_mib: 0,
                            commit_gen: snapshot_gen,
                        },
                        req_info: None,
                    });
                }
            }
        }

        let mut guard = self.accounting.lock().unwrap_or_else(|e| e.into_inner());
        guard.reconciled_shards.insert(shard_id);
        guard.tracked_live.retain(|job_id, charge| {
            charge.shard_id != shard_id
                || charge.commit_gen > snapshot_gen
                || live_ids.contains(job_id)
        });
        for item in fetched_details {
            guard.tracked_live.entry(item.job_id).or_insert(item.charge);
            if let Some((req_id, deadline)) = item.req_info {
                guard.insert_known_request(
                    shard_id,
                    item.charge.tenant_id,
                    req_id,
                    item.job_id,
                    deadline,
                    now_unix_ms,
                );
            }
        }
        guard
            .known_requests
            .retain(|_, v| v.deadline_unix_ms >= now_unix_ms);
        guard.enforce_known_requests_cap(now_unix_ms);
    }

    /// Reconcile live jobs on `shard_id` using the current commit generation.
    ///
    /// Callers issuing an asynchronous/RPC snapshot fetch SHOULD capture
    /// [`Self::current_commit_gen`] BEFORE calling `list_jobs_for_shard` and invoke
    /// [`Self::reconcile_shard_with_gen`] to avoid stale-snapshot ABA races.
    pub fn reconcile_shard<F>(
        &self,
        shard_id: ShardId,
        summaries: &[JobSummary],
        now_unix_ms: u64,
        query_job: F,
    ) where
        F: FnMut(JobId) -> Option<JobQueryStatus>,
    {
        let snapshot_gen = self.current_commit_gen();
        self.reconcile_shard_with_gen(shard_id, summaries, snapshot_gen, now_unix_ms, query_job);
    }

    /// Enforce tenant enabled state, token-bucket rate limit, and per-shard/per-tier
    /// concurrent-job & memory quotas for an incoming create/resume request.
    ///
    /// - If `tenant_id` is NOT registered in this registry (legacy G1 mode), returns
    ///   `Ok(QuotaReservation::noop())` immediately.
    /// - If `(shard_id, tenant_id, request_id)` is an unexpired idempotent retry or already
    ///   in flight, skips quota charging and returns `Ok(QuotaReservation::noop())`.
    /// - On first create against an un-reconciled shard (API cold start) OR when local live
    ///   usage appears at/over quota, reconciles against the shard log using a pre-fetch
    ///   `commit_gen` snapshot guard before deciding to accept or reject.
    #[allow(clippy::too_many_arguments)]
    pub fn try_reserve_create<FL, FQ>(
        &self,
        tenant_id: TenantId,
        shard_id: ShardId,
        request_id: RequestId,
        tier: JobTier,
        memory_mib: u32,
        deadline_unix_ms: u64,
        shard_count: u16,
        now_unix_ms: u64,
        mut fetch_shard_jobs: FL,
        mut query_job: FQ,
    ) -> Result<QuotaReservation, QuotaDenial>
    where
        FL: FnMut() -> Option<Vec<JobSummary>>,
        FQ: FnMut(JobId) -> Option<JobQueryStatus>,
    {
        let Some(tenant) = self.get_tenant(tenant_id) else {
            return Ok(QuotaReservation::noop());
        };
        if !tenant.enabled {
            return Err(QuotaDenial::TenantDisabled { tenant_id });
        }

        // Fast-path idempotent retry / in-flight duplicate check: never double-count or reject!
        let needs_cold_reconcile = {
            let guard = self.accounting.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_known_or_inflight(shard_id, tenant_id, request_id, now_unix_ms) {
                return Ok(QuotaReservation::noop());
            }
            !guard.reconciled_shards.contains(&shard_id)
        };

        // Token-bucket rate limiting (atomic global + per-tier check).
        let tier_quota = tenant.quota_for_tier(tier);
        self.check_rate_limits(&tenant, tier, tier_quota)?;

        // Cold-start reconciliation (M5): import any pre-existing live jobs on this shard
        // once before fast-pathing creates so restarted API fronts cannot overshoot 2x quota.
        if needs_cold_reconcile {
            let snap_gen = self.current_commit_gen();
            if let Some(summaries) = fetch_shard_jobs() {
                self.reconcile_shard_with_gen(
                    shard_id,
                    &summaries,
                    snap_gen,
                    now_unix_ms,
                    &mut query_job,
                );
            }
        }

        let max_jobs = tier_quota.per_shard_max_concurrent_jobs(tenant.quota_mode, shard_count);
        let max_mem = tier_quota.per_shard_max_memory_mib(tenant.quota_mode, shard_count);
        let req_mem = u64::from(memory_mib);

        // First attempt against in-memory tracked live jobs (zero RPC fast path after warm-up).
        match self.try_insert_reservation(
            tenant_id,
            shard_id,
            request_id,
            tier,
            req_mem,
            deadline_unix_ms,
            now_unix_ms,
            max_jobs,
            max_mem,
        ) {
            ReserveAttempt::Reserved(res) => return Ok(res),
            ReserveAttempt::IdempotentHit => return Ok(QuotaReservation::noop()),
            ReserveAttempt::Exceeded(_) => {}
        }

        // Reconcile against the owning shard's authoritative job list to release any exited jobs
        // (capturing `commit_gen` BEFORE fetching to prevent stale-snapshot ABA races).
        let snap_gen = self.current_commit_gen();
        if let Some(summaries) = fetch_shard_jobs() {
            self.reconcile_shard_with_gen(
                shard_id,
                &summaries,
                snap_gen,
                now_unix_ms,
                &mut query_job,
            );
        }

        match self.try_insert_reservation(
            tenant_id,
            shard_id,
            request_id,
            tier,
            req_mem,
            deadline_unix_ms,
            now_unix_ms,
            max_jobs,
            max_mem,
        ) {
            ReserveAttempt::Reserved(res) => Ok(res),
            ReserveAttempt::IdempotentHit => Ok(QuotaReservation::noop()),
            ReserveAttempt::Exceeded(denial) => Err(denial),
        }
    }

    /// The job a committed create with this request id made, while the registry remembers it.
    pub fn known_request_job(
        &self,
        shard_id: ShardId,
        tenant_id: TenantId,
        request_id: RequestId,
        now_unix_ms: u64,
    ) -> Option<JobId> {
        let guard = self.accounting.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .known_requests
            .get(&(shard_id, tenant_id, request_id))
            .filter(|e| e.deadline_unix_ms >= now_unix_ms && !e.job_id.is_zero())
            .map(|e| e.job_id)
    }

    /// Take one create token from a registered tenant's rate limits (a no-op for others).
    pub fn charge_create_rate(
        &self,
        tenant_id: TenantId,
        tier: JobTier,
    ) -> Result<(), QuotaDenial> {
        let Some(tenant) = self.get_tenant(tenant_id) else {
            return Ok(());
        };
        self.check_rate_limits(&tenant, tier, tenant.quota_for_tier(tier))
    }

    fn check_rate_limits(
        &self,
        tenant: &TenantRecord,
        tier: JobTier,
        tier_quota: TierQuota,
    ) -> Result<(), QuotaDenial> {
        let now = Instant::now();
        let mut rl = self.rate_limiters.lock().unwrap_or_else(|e| e.into_inner());

        // Atomic dual check (M4): ensure BOTH global and per-tier buckets have capacity
        // BEFORE debiting either, so throttling in one tier never drains the global bucket.
        if let Some((rate, burst)) = tenant.global_rate_limit {
            let bucket = rl
                .per_tenant
                .entry(tenant.tenant_id)
                .or_insert_with(|| TokenBucket::new(rate, burst, now));
            bucket.reconfigure(rate, burst, now);
            if let Err((retry_after_secs, retry_after_ms)) = bucket.check_available(now) {
                return Err(QuotaDenial::RateLimited {
                    tenant_id: tenant.tenant_id,
                    tier,
                    retry_after_secs,
                    retry_after_ms,
                });
            }
        }

        let burst = tier_quota.effective_burst();
        let tier_bucket = rl
            .per_tier
            .entry((tenant.tenant_id, tier))
            .or_insert_with(|| TokenBucket::new(tier_quota.max_create_rate_per_sec, burst, now));
        tier_bucket.reconfigure(tier_quota.max_create_rate_per_sec, burst, now);
        if let Err((retry_after_secs, retry_after_ms)) = tier_bucket.check_available(now) {
            return Err(QuotaDenial::RateLimited {
                tenant_id: tenant.tenant_id,
                tier,
                retry_after_secs,
                retry_after_ms,
            });
        }

        // Both passed -> debit atomically under the same lock.
        tier_bucket.consume();
        if tenant.global_rate_limit.is_some()
            && let Some(global_bucket) = rl.per_tenant.get_mut(&tenant.tenant_id)
        {
            global_bucket.consume();
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn try_insert_reservation(
        &self,
        tenant_id: TenantId,
        shard_id: ShardId,
        request_id: RequestId,
        tier: JobTier,
        req_mem: u64,
        deadline_unix_ms: u64,
        now_unix_ms: u64,
        max_jobs: u32,
        max_mem: u64,
    ) -> ReserveAttempt {
        let mut guard = self.accounting.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_known_or_inflight(shard_id, tenant_id, request_id, now_unix_ms) {
            return ReserveAttempt::IdempotentHit;
        }
        let (cur_jobs, cur_mem) = guard.shard_usage(shard_id, tenant_id, tier);
        if cur_jobs.saturating_add(1) > max_jobs {
            return ReserveAttempt::Exceeded(QuotaDenial::ConcurrentJobsExceeded {
                tenant_id,
                shard_id,
                tier,
                current: cur_jobs,
                limit: max_jobs,
            });
        }
        if cur_mem.saturating_add(req_mem) > max_mem {
            return ReserveAttempt::Exceeded(QuotaDenial::MemoryQuotaExceeded {
                tenant_id,
                shard_id,
                tier,
                current_mib: cur_mem,
                requested_mib: req_mem,
                limit_mib: max_mem,
            });
        }
        let reservation_id = self.next_reservation_id.fetch_add(1, Ordering::Relaxed);
        guard.pending.insert(
            reservation_id,
            PendingReservation {
                tenant_id,
                shard_id,
                request_id,
                tier,
                memory_mib: req_mem,
            },
        );
        *guard
            .pending_requests
            .entry((shard_id, tenant_id, request_id))
            .or_insert(0) += 1;
        ReserveAttempt::Reserved(QuotaReservation {
            inner: Some(ActiveReservation {
                accounting: Arc::clone(&self.accounting),
                reservation_id,
                tenant_id,
                shard_id,
                request_id,
                tier,
                memory_mib: req_mem,
                deadline_unix_ms,
                now_unix_ms,
            }),
        })
    }

    /// Compute a reconciled quota & usage snapshot for `tenant_id` across `shard_ids`.
    pub fn quota_snapshot(
        &self,
        tenant_id: TenantId,
        shard_ids: &[ShardId],
    ) -> Option<TenantQuotaSnapshot> {
        let tenant = self.get_tenant(tenant_id)?;
        let shard_count = u16::try_from(shard_ids.len().max(1)).unwrap_or(u16::MAX);
        let assigned_home = match tenant.quota_mode {
            TenantQuotaMode::HomeShard => {
                let slot = home_shard(tenant_id, shard_count) as usize;
                shard_ids.get(slot).copied().or(Some(slot as ShardId))
            }
            TenantQuotaMode::SplitAcrossShards => None,
        };

        let guard = self.accounting.lock().unwrap_or_else(|e| e.into_inner());
        let build_tier = |tier: JobTier, cfg: TierQuota| -> TierQuotaUsage {
            let mut per_shard = BTreeMap::new();
            let mut total_jobs = 0u32;
            let mut total_mem = 0u64;
            for &sid in shard_ids {
                let (jobs, mem) = guard.shard_usage(sid, tenant_id, tier);
                total_jobs = total_jobs.saturating_add(jobs);
                total_mem = total_mem.saturating_add(mem);
                per_shard.insert(
                    sid,
                    ShardUsage {
                        active_jobs: jobs,
                        active_memory_mib: mem,
                    },
                );
            }
            TierQuotaUsage {
                tier,
                configured: cfg,
                per_shard_max_concurrent_jobs: cfg
                    .per_shard_max_concurrent_jobs(tenant.quota_mode, shard_count),
                per_shard_max_memory_mib: cfg
                    .per_shard_max_memory_mib(tenant.quota_mode, shard_count),
                total_active_jobs: total_jobs,
                total_active_memory_mib: total_mem,
                per_shard,
            }
        };

        Some(TenantQuotaSnapshot {
            tenant_id: tenant.tenant_id,
            name: tenant.name,
            quota_mode: tenant.quota_mode,
            enabled: tenant.enabled,
            shard_count,
            home_shard: assigned_home,
            on_demand: build_tier(JobTier::OnDemand, tenant.on_demand),
            spot: build_tier(JobTier::Spot, tenant.spot),
            batch: build_tier(JobTier::Batch, tenant.batch),
        })
    }
}

enum ReserveAttempt {
    Reserved(QuotaReservation),
    IdempotentHit,
    Exceeded(QuotaDenial),
}

fn parse_structured_key_id(token: &str) -> Option<&str> {
    let rest = token.strip_prefix("rvk_")?;
    let (key_id, secret) = rest.split_once('.')?;
    if key_id.is_empty() || secret.is_empty() {
        return None;
    }
    Some(key_id)
}

/// Constant-time byte-slice comparison preventing timing side-channels.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Iterated, salted, domain-separated SHA-256 hash for API key verification.
pub(crate) fn salted_key_hash(salt: &[u8; 16], key: &[u8]) -> [u8; 32] {
    let mut buf = Vec::with_capacity(KEY_HASH_DOMAIN.len() + salt.len() + 1 + key.len());
    buf.extend_from_slice(KEY_HASH_DOMAIN);
    buf.extend_from_slice(salt);
    buf.push(0);
    buf.extend_from_slice(key);
    let mut digest = sha256(&buf);
    let mut round_buf = [0u8; 48];
    for _ in 1..KEY_HASH_ROUNDS {
        round_buf[0..32].copy_from_slice(&digest);
        round_buf[32..48].copy_from_slice(salt);
        digest = sha256(&round_buf);
    }
    digest
}

/// Pure-Rust FIPS 180-4 SHA-256 implementation (zero external dependencies, `#![forbid(unsafe_code)]`).
pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    const H0: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut state = H0;
    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Derive a tenant-scoped, domain-separated `RequestId` from `(tenant_id, client_request_id)`
/// so two tenants submitting the exact same `request_id` can never collide in `ShardLog.dedup`
/// while retries by the same tenant deterministically produce the identical scoped key (B5).
pub(crate) fn scope_request_id_for_tenant(
    tenant_id: TenantId,
    client_request_id: RequestId,
) -> RequestId {
    let mut input = Vec::with_capacity(TENANT_REQ_ID_DOMAIN.len() + 8 + 16);
    input.extend_from_slice(TENANT_REQ_ID_DOMAIN);
    input.extend_from_slice(&tenant_id.to_le_bytes());
    input.extend_from_slice(&client_request_id);
    let digest = sha256(&input);
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

/// Fill `out` strictly from the OS CSPRNG (`/dev/urandom`). Fails closed on I/O error
/// rather than falling back to non-cryptographic hashing (Minor 3).
pub(crate) fn fill_random_bytes(out: &mut [u8]) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::fs::File;
        use std::io::Read;
        let mut f =
            File::open("/dev/urandom").map_err(|e| format!("failed to open /dev/urandom: {e}"))?;
        f.read_exact(out)
            .map_err(|e| format!("failed to read from /dev/urandom: {e}"))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = out;
        Err("OS CSPRNG (/dev/urandom) unavailable on this platform".to_owned())
    }
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_infra_log::JobState;
    use rvisor_protocol::{Attempt, PlacementEpoch};
    use std::time::Duration;

    #[test]
    fn sha256_matches_nist_fips_180_4_vectors() {
        assert_eq!(
            encode_hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            encode_hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            encode_hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn batch_tier_has_its_own_quota_line() {
        let mut rec = TenantRecord::new(10, "acme", TenantQuotaMode::HomeShard);
        assert_eq!(
            rec.quota_for_tier(JobTier::Batch),
            TierQuota::default_batch()
        );
        rec.batch = TierQuota::new(3, 1, 64);
        assert_eq!(rec.quota_for_tier(JobTier::Batch), TierQuota::new(3, 1, 64));
        assert_eq!(rec.quota_for_tier(JobTier::Spot), TierQuota::default_spot());
    }

    #[test]
    fn salted_api_keys_verify_redact_and_revoke() {
        let reg = TenantRegistry::new();
        reg.create_tenant(TenantRecord::new(10, "acme", TenantQuotaMode::HomeShard))
            .unwrap();

        let issued = reg.issue_api_key(10, "prod-key").unwrap();
        assert!(issued.plaintext_key.starts_with("rvk_"));
        assert!(!format!("{issued:?}").contains(&issued.plaintext_key));

        assert_eq!(reg.authenticate_token(&issued.plaintext_key), Some(10));
        assert_eq!(reg.authenticate_token("rvk_wrong.deadbeef"), None);

        let custom = reg
            .register_api_key(10, "custom-key", "super-secret-custom-token")
            .unwrap();
        assert_eq!(
            reg.authenticate_token("super-secret-custom-token"),
            Some(10)
        );
        assert!(!format!("{custom:?}").contains("super-secret-custom-token"));

        assert!(reg.revoke_api_key(10, &issued.metadata.key_id).unwrap());
        assert_eq!(reg.authenticate_token(&issued.plaintext_key), None);
        assert_eq!(
            reg.authenticate_token("super-secret-custom-token"),
            Some(10)
        );
    }

    #[test]
    fn token_bucket_enforces_burst_refill_and_retry_after() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(10, 2, start);
        assert!(bucket.try_acquire(start).is_ok());
        assert!(bucket.try_acquire(start).is_ok());
        let (secs, ms) = bucket.try_acquire(start).unwrap_err();
        assert!(secs >= 1);
        assert!((90..=110).contains(&ms), "expected ~100ms, got {ms}ms");

        // After 100ms at 10/s, 1 token has refilled.
        let later = start + Duration::from_millis(100);
        assert!(bucket.try_acquire(later).is_ok());
        assert!(bucket.try_acquire(later).is_err());
    }

    #[test]
    fn quotas_enforce_per_tier_skip_idempotent_retries_and_release_on_exit() {
        let reg = TenantRegistry::new();
        let mut tenant = TenantRecord::new(7, "quota-test", TenantQuotaMode::HomeShard);
        tenant.on_demand = TierQuota::new(2, 100, 1024);
        tenant.spot = TierQuota::new(1, 100, 512);
        reg.create_tenant(tenant).unwrap();

        let req1 = [1u8; 16];
        let req2 = [2u8; 16];
        let req3 = [3u8; 16];
        let req_spot1 = [4u8; 16];
        let req_spot2 = [5u8; 16];

        // Create two 512 MiB on-demand jobs -> fills both count (2/2) and memory (1024/1024).
        let r1 = reg
            .try_reserve_create(
                7,
                0,
                req1,
                JobTier::OnDemand,
                512,
                99_999,
                3,
                1_000,
                || None,
                |_| None,
            )
            .unwrap();
        r1.commit(JobId::new(0, 1), false);

        let r2 = reg
            .try_reserve_create(
                7,
                0,
                req2,
                JobTier::OnDemand,
                512,
                99_999,
                3,
                1_000,
                || None,
                |_| None,
            )
            .unwrap();
        r2.commit(JobId::new(0, 2), false);

        // Idempotent retry of req1 MUST succeed without being rejected or double-charged!
        let retry = reg
            .try_reserve_create(
                7,
                0,
                req1,
                JobTier::OnDemand,
                512,
                99_999,
                3,
                1_000,
                || None,
                |_| None,
            )
            .unwrap();
        retry.commit(JobId::new(0, 1), true);

        // Third on-demand job rejected with ConcurrentJobsExceeded.
        let live_both = vec![
            JobSummary {
                job_id: JobId::new(0, 1),
                tenant_id: 7,
                runtime: rvisor_protocol::JobRuntime::Rvisor,
                tier: JobTier::OnDemand,
                preemption_outcome: rvisor_protocol::PreemptionOutcome::Move,
                cpu_millis: 1000,
                memory_mib: 512,
                state: JobState::Running,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                control_endpoint: String::new(),
                exit_code: None,
                exit_reason: None,
            },
            JobSummary {
                job_id: JobId::new(0, 2),
                tenant_id: 7,
                runtime: rvisor_protocol::JobRuntime::Rvisor,
                tier: JobTier::OnDemand,
                preemption_outcome: rvisor_protocol::PreemptionOutcome::Move,
                cpu_millis: 1000,
                memory_mib: 512,
                state: JobState::Running,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                control_endpoint: String::new(),
                exit_code: None,
                exit_reason: None,
            },
        ];
        let denied = reg.try_reserve_create(
            7,
            0,
            req3,
            JobTier::OnDemand,
            256,
            99_999,
            3,
            1_000,
            || Some(live_both.clone()),
            |_| None,
        );
        assert!(matches!(
            denied,
            Err(QuotaDenial::ConcurrentJobsExceeded {
                current: 2,
                limit: 2,
                ..
            })
        ));

        // Spot tier has its own independent quota!
        let rs1 = reg
            .try_reserve_create(
                7,
                0,
                req_spot1,
                JobTier::Spot,
                512,
                99_999,
                3,
                1_000,
                || None,
                |_| None,
            )
            .unwrap();
        rs1.commit(JobId::new(0, 3), false);

        // Second spot job exceeds spot quota (1/1).
        assert!(matches!(
            reg.try_reserve_create(
                7,
                0,
                req_spot2,
                JobTier::Spot,
                256,
                99_999,
                3,
                1_000,
                || None,
                |_| None
            ),
            Err(QuotaDenial::ConcurrentJobsExceeded {
                tier: JobTier::Spot,
                ..
            })
        ));

        // Once job 0:1 transitions to Exited in the shard log, on-demand job 3 succeeds!
        let after_exit = vec![
            JobSummary {
                job_id: JobId::new(0, 1),
                tenant_id: 7,
                runtime: rvisor_protocol::JobRuntime::Rvisor,
                tier: JobTier::OnDemand,
                preemption_outcome: rvisor_protocol::PreemptionOutcome::Move,
                cpu_millis: 1000,
                memory_mib: 512,
                state: JobState::Exited,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                control_endpoint: String::new(),
                exit_code: Some(0),
                exit_reason: None,
            },
            JobSummary {
                job_id: JobId::new(0, 2),
                tenant_id: 7,
                runtime: rvisor_protocol::JobRuntime::Rvisor,
                tier: JobTier::OnDemand,
                preemption_outcome: rvisor_protocol::PreemptionOutcome::Move,
                cpu_millis: 1000,
                memory_mib: 512,
                state: JobState::Running,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                control_endpoint: String::new(),
                exit_code: None,
                exit_reason: None,
            },
        ];
        let r3 = reg
            .try_reserve_create(
                7,
                0,
                req3,
                JobTier::OnDemand,
                512,
                99_999,
                3,
                1_000,
                || Some(after_exit.clone()),
                |_| None,
            )
            .expect("quota should be released after job 0:1 exited");
        r3.commit(JobId::new(0, 4), false);
    }

    #[test]
    fn reconcile_shard_with_gen_preserves_newer_concurrent_commits_against_aba() {
        let reg = TenantRegistry::new();
        let mut t = TenantRecord::new(42, "aba-co", TenantQuotaMode::HomeShard);
        t.on_demand = TierQuota {
            max_concurrent_jobs: 2,
            max_create_rate_per_sec: 1000,
            burst_override: None,
            max_memory_mib: 4096,
        };
        reg.create_tenant(t).unwrap();

        let r1 = reg
            .try_reserve_create(
                42,
                0,
                [1u8; 16],
                JobTier::OnDemand,
                512,
                99_999,
                1,
                1_000,
                || None,
                |_| None,
            )
            .unwrap();
        r1.commit(JobId::new(0, 1), false);

        // Snapshot generation BEFORE concurrent job 2 commits (simulating a stale
        // `list_jobs_for_shard` snapshot taken concurrently with a new create, B8).
        let stale_gen = reg.current_commit_gen();

        let r2 = reg
            .try_reserve_create(
                42,
                0,
                [2u8; 16],
                JobTier::OnDemand,
                512,
                99_999,
                1,
                1_000,
                || None,
                |_| None,
            )
            .unwrap();
        r2.commit(JobId::new(0, 2), false);

        // Stale snapshot only contains job 0:1 -> MUST preserve newer job 0:2!
        let stale_snapshot = vec![JobSummary {
            job_id: JobId::new(0, 1),
            tenant_id: 42,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            tier: JobTier::OnDemand,
            preemption_outcome: rvisor_protocol::PreemptionOutcome::Move,
            cpu_millis: 1000,
            memory_mib: 512,
            state: JobState::Running,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            control_endpoint: String::new(),
            exit_code: None,
            exit_reason: None,
        }];
        reg.reconcile_shard_with_gen(0, &stale_snapshot, stale_gen, 1_000, |_| None);

        let snap = reg.quota_snapshot(42, &[0]).unwrap();
        assert_eq!(
            snap.on_demand.total_active_jobs, 2,
            "stale snapshot MUST NOT evict concurrently committed job 0:2"
        );
        assert_eq!(snap.on_demand.total_active_memory_mib, 1024);

        // A 3rd create MUST still be denied because 2/2 are active!
        assert!(matches!(
            reg.try_reserve_create(
                42,
                0,
                [3u8; 16],
                JobTier::OnDemand,
                512,
                99_999,
                1,
                1_000,
                || None,
                |_| None,
            ),
            Err(QuotaDenial::ConcurrentJobsExceeded {
                current: 2,
                limit: 2,
                ..
            })
        ));

        // Reconciling with a FRESH generation captured AFTER job 0:2 committed DOES evict
        // job 0:2 if the shard log no longer reports it as live.
        let fresh_gen = reg.current_commit_gen();
        reg.reconcile_shard_with_gen(0, &stale_snapshot, fresh_gen, 1_000, |_| None);
        let snap2 = reg.quota_snapshot(42, &[0]).unwrap();
        assert_eq!(snap2.on_demand.total_active_jobs, 1);
    }

    #[test]
    fn dual_rate_limit_is_atomic_and_does_not_starve_on_demand_when_spot_throttled() {
        let reg = TenantRegistry::new();
        let mut t = TenantRecord::new(55, "atomic-rl", TenantQuotaMode::HomeShard);
        // Global allows burst=2; spot allows burst=1; on-demand allows burst=2.
        t.global_rate_limit = Some((1, 2));
        t.spot = TierQuota {
            max_concurrent_jobs: 10,
            max_create_rate_per_sec: 1,
            burst_override: Some(1),
            max_memory_mib: 8192,
        };
        t.on_demand = TierQuota {
            max_concurrent_jobs: 10,
            max_create_rate_per_sec: 1,
            burst_override: Some(2),
            max_memory_mib: 8192,
        };
        reg.create_tenant(t).unwrap();

        // 1st spot succeeds (global: 2->1, spot: 1->0).
        let s1 = reg
            .try_reserve_create(
                55,
                0,
                [10u8; 16],
                JobTier::Spot,
                128,
                99_999,
                1,
                1_000,
                || None,
                |_| None,
            )
            .unwrap();
        s1.commit(JobId::new(0, 1), false);

        // Hammer 5 throttled spot creates -> spot is empty, MUST NOT drain the remaining
        // global token (M4)!
        for i in 11..=15u8 {
            assert!(matches!(
                reg.try_reserve_create(
                    55,
                    0,
                    [i; 16],
                    JobTier::Spot,
                    128,
                    99_999,
                    1,
                    1_000,
                    || None,
                    |_| None,
                ),
                Err(QuotaDenial::RateLimited {
                    tier: JobTier::Spot,
                    ..
                })
            ));
        }

        // Immediate on-demand create MUST succeed because the global token was not drained!
        let od1 = reg
            .try_reserve_create(
                55,
                0,
                [20u8; 16],
                JobTier::OnDemand,
                128,
                99_999,
                1,
                1_000,
                || None,
                |_| None,
            )
            .expect("on-demand must not be starved by rejected spot calls");
        od1.commit(JobId::new(0, 2), false);
    }

    #[test]
    fn cold_start_reconciliation_inflight_retry_and_known_request_ttl_cap() {
        let reg = TenantRegistry::new();
        let mut t = TenantRecord::new(66, "m5-quota", TenantQuotaMode::HomeShard);
        t.on_demand = TierQuota {
            max_concurrent_jobs: 1,
            max_create_rate_per_sec: 1000,
            burst_override: None,
            max_memory_mib: 1024,
        };
        reg.create_tenant(t).unwrap();

        // M5.1: Cold-start API front reconciles live shard jobs once on first create!
        let preexisting = vec![JobSummary {
            job_id: JobId::new(0, 1),
            tenant_id: 66,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            tier: JobTier::OnDemand,
            preemption_outcome: rvisor_protocol::PreemptionOutcome::Move,
            cpu_millis: 1000,
            memory_mib: 512,
            state: JobState::Running,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            control_endpoint: String::new(),
            exit_code: None,
            exit_reason: None,
        }];
        let denied = reg.try_reserve_create(
            66,
            0,
            [1u8; 16],
            JobTier::OnDemand,
            256,
            99_999,
            1,
            1_000,
            || Some(preexisting.clone()),
            |_| None,
        );
        assert!(
            matches!(
                denied,
                Err(QuotaDenial::ConcurrentJobsExceeded {
                    current: 1,
                    limit: 1,
                    ..
                })
            ),
            "cold-start reconciliation must observe pre-existing shard job: {:?}",
            denied.err()
        );

        // M5.2: Concurrent in-flight identical request_id retry is not rejected as quota_exceeded!
        let reg2 = TenantRegistry::new();
        let mut t2 = TenantRecord::new(67, "inflight", TenantQuotaMode::HomeShard);
        t2.on_demand = TierQuota {
            max_concurrent_jobs: 1,
            max_create_rate_per_sec: 1000,
            burst_override: None,
            max_memory_mib: 1024,
        };
        reg2.create_tenant(t2).unwrap();

        let inflight_req = [0xAA; 16];
        let r1 = reg2
            .try_reserve_create(
                67,
                0,
                inflight_req,
                JobTier::OnDemand,
                512,
                u64::MAX, // M5.3: u64::MAX deadline must be clamped to bounded TTL
                1,
                5_000,
                || Some(Vec::new()),
                |_| None,
            )
            .unwrap();
        // While r1 is uncommitted (in-flight), identical request_id passes as idempotent retry...
        let r1_dup = reg2
            .try_reserve_create(
                67,
                0,
                inflight_req,
                JobTier::OnDemand,
                512,
                u64::MAX,
                1,
                5_000,
                || Some(Vec::new()),
                |_| None,
            )
            .expect("in-flight retry of same request_id must not hit 403 quota_exceeded");
        // ...while a DIFFERENT request_id is rejected at 1/1!
        assert!(matches!(
            reg2.try_reserve_create(
                67,
                0,
                [0xBB; 16],
                JobTier::OnDemand,
                512,
                99_999,
                1,
                5_000,
                || Some(Vec::new()),
                |_| None,
            ),
            Err(QuotaDenial::ConcurrentJobsExceeded {
                current: 1,
                limit: 1,
                ..
            })
        ));
        r1.commit(JobId::new(0, 1), false);
        r1_dup.commit(JobId::new(0, 1), true);

        // M5.3: Verify deadline was clamped so advancing past MAX_KNOWN_REQUEST_TTL_MS prunes it.
        {
            let guard = reg2.accounting.lock().unwrap();
            let entry = guard
                .known_requests
                .get(&(0, 67, inflight_req))
                .expect("known request recorded");
            assert!(
                entry.deadline_unix_ms <= 5_000 + MAX_KNOWN_REQUEST_TTL_MS,
                "u64::MAX deadline must be clamped"
            );
        }
        reg2.reconcile_shard(0, &[], 5_000 + MAX_KNOWN_REQUEST_TTL_MS + 1, |_| None);
        {
            let guard = reg2.accounting.lock().unwrap();
            assert!(!guard.known_requests.contains_key(&(0, 67, inflight_req)));
        }
    }

    #[test]
    fn custom_rvk_prefixed_key_is_not_shadowed_by_structured_lookup() {
        let reg = TenantRegistry::new();
        reg.create_tenant(TenantRecord::new(
            88,
            "custom-rvk",
            TenantQuotaMode::HomeShard,
        ))
        .unwrap();
        let custom_with_prefix = "rvk_custom_not_structured.secret_suffix";
        reg.register_api_key(88, "legacy-rvk", custom_with_prefix)
            .unwrap();
        assert_eq!(reg.authenticate_token(custom_with_prefix), Some(88));
    }
}
