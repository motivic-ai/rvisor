use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use rvisor_common::id::{ID_PREFIX_KEY, format_opaque_id_from_bytes, format_opaque_id_u64};
use rvisor_infra_log::JobQueryStatus;
use rvisor_infra_log::rpc::JobSummary;
use rvisor_protocol::{JobId, JobTier, ProjectId, RequestId, ShardId};

use crate::router::{TenantQuotaMode, home_shard};

use super::model::{
    ApiKeyMetadata, IssuedApiKey, KEY_HASH_DOMAIN, KEY_HASH_ROUNDS, QuotaDenial, ShardUsage,
    StoredApiKey, TENANT_REQ_ID_DOMAIN, TenancyError, TenantQuotaSnapshot, TenantRecord, TierQuota,
    TierQuotaUsage,
};
use super::quota::{
    ActiveReservation, LiveJobCharge, PendingReservation, QuotaAccountingState, QuotaReservation,
    TokenBucket,
};

struct RegistryData {
    tenants: BTreeMap<ProjectId, TenantRecord>,
    /// Structured keys (`rvk_<key_id>.<secret>`) indexed by `key_id` for O(1) lookup.
    structured_keys: HashMap<String, StoredApiKey>,
    /// Caller-provided custom keys (arbitrary strings), stored strictly as salted hashes.
    custom_keys: Vec<StoredApiKey>,
}

struct RateLimiterState {
    per_tier: HashMap<(ProjectId, JobTier), TokenBucket>,
    per_tenant: HashMap<ProjectId, TokenBucket>,
}

/// Thread-safe multi-tenant registry managing tenant definitions, salted API keys,
/// per-tenant token-bucket rate limiters, and per-shard/per-tier live quotas.
#[derive(Clone)]
pub struct TenantRegistry {
    data: Arc<RwLock<RegistryData>>,
    rate_limiters: Arc<Mutex<RateLimiterState>>,
    pub(super) accounting: Arc<Mutex<QuotaAccountingState>>,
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
    pub fn get_tenant(&self, tenant_id: ProjectId) -> Option<TenantRecord> {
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
    pub fn quota_mode_for(&self, tenant_id: ProjectId) -> TenantQuotaMode {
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
        tenant_id: ProjectId,
        label: impl Into<String>,
    ) -> Result<IssuedApiKey, TenancyError> {
        let _seq = self.next_key_seq.fetch_add(1, Ordering::Relaxed);
        let mut id_rand = [0u8; 16];
        fill_random_bytes(&mut id_rand).map_err(TenancyError::RngFailed)?;
        let key_id = format_opaque_id_from_bytes(ID_PREFIX_KEY, &id_rand);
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
        tenant_id: ProjectId,
        label: impl Into<String>,
        plaintext_key: impl Into<String>,
    ) -> Result<IssuedApiKey, TenancyError> {
        let key = plaintext_key.into();
        let trimmed = Self::validate_api_key_format(&key)?;
        let seq = self.next_key_seq.fetch_add(1, Ordering::Relaxed);
        let key_id = format_opaque_id_u64(ID_PREFIX_KEY, seq);
        // Always place caller-supplied keys in `custom_keys` so structured-prefix lookups
        // can never shadow a custom key starting with `rvk_`.
        self.store_api_key_internal(tenant_id, key_id, label.into(), trimmed.to_owned(), false)
    }

    fn store_api_key_internal(
        &self,
        tenant_id: ProjectId,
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
    pub fn list_api_keys(&self, tenant_id: ProjectId) -> Result<Vec<ApiKeyMetadata>, TenancyError> {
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
    pub fn revoke_api_key(&self, tenant_id: ProjectId, key_id: &str) -> Result<bool, TenancyError> {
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

    /// Enable or disable an existing tenant record in place.
    pub fn set_tenant_enabled(
        &self,
        tenant_id: ProjectId,
        enabled: bool,
    ) -> Result<bool, TenancyError> {
        let mut guard = self.data.write().unwrap_or_else(|e| e.into_inner());
        let Some(rec) = guard.tenants.get_mut(&tenant_id) else {
            return Err(TenancyError::TenantNotFound(tenant_id));
        };
        let changed = rec.enabled != enabled;
        rec.enabled = enabled;
        Ok(changed)
    }

    /// Verify a bearer token against stored salted SHA-256 tenant API keys in constant time.
    ///
    /// Returns `Some(tenant_id)` if the key is valid and not revoked (even if the tenant is
    /// disabled — caller checks `enabled` separately to return `403` vs `401`).
    pub fn authenticate_token(&self, token: &str) -> Option<ProjectId> {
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
        let mut matched: Option<ProjectId> = None;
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
        let registered_tenants: HashSet<ProjectId> = {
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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

/// SHA-256 digest via `ring::digest::SHA256`.
pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// Derive a tenant-scoped, domain-separated `RequestId` from `(tenant_id, client_request_id)`
/// so two tenants submitting the exact same `request_id` can never collide in `ShardLog.dedup`
/// while retries by the same tenant deterministically produce the identical scoped key (B5).
pub(crate) fn scope_request_id_for_tenant(
    tenant_id: ProjectId,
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
    rvisor_common::hex::encode_lower(bytes)
}

pub(super) fn now_unix_ms() -> u64 {
    use rvisor_common::clock::{Clock, SystemClock};
    SystemClock.now_unix_ms()
}
