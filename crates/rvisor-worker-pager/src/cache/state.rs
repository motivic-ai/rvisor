use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use rvisor_blob::{BlobId, FramedHeader, LeafManifest};
use rvisor_protocol::{JobId, ProjectId};

use crate::presence::PresenceRecord;

use super::{CacheAccountingMode, file_charge};

#[derive(Clone, Debug)]
pub(super) enum BackingLayout {
    Raw,
    Framed(Arc<FramedHeader>),
}

#[derive(Clone, Debug)]
pub(super) struct BlobMetadata {
    pub(super) manifest: Option<Arc<LeafManifest>>,
    pub(super) total_len: u64,
    pub(super) layout: BackingLayout,
}

pub(super) struct CachedBlobEntry {
    pub(super) path: PathBuf,
    pub(super) presence_path: PathBuf,
    pub(super) presence: PresenceRecord,
    pub(super) committed_bytes: u64,
    pub(super) last_access: u64,
    /// The tick the entry was made at: another value means another file.
    pub(super) generation: u64,
    /// Per-blob lock serializing `.pres` atomic writes across concurrent fetch units of the same blob.
    pub(super) persist_lock: Arc<Mutex<()>>,
}

/// Maximum times a resolve or unit write retries when its cache file is replaced or leased
/// underneath it before giving up.
pub(super) const MAX_RESOLVE_RETRIES: usize = 8;

/// Per-job burst and refill rate for failed slow resolves reaching upstream.
const FAILED_RESOLVE_BURST: f64 = 8.0;
const FAILED_RESOLVE_REFILL_PER_SEC: f64 = 1.0;

pub(super) struct FailureLimiter {
    tokens: f64,
    last_refill: Instant,
}

impl FailureLimiter {
    fn new() -> Self {
        Self {
            tokens: FAILED_RESOLVE_BURST,
            last_refill: Instant::now(),
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        if elapsed > 0.0 {
            self.tokens =
                (self.tokens + elapsed * FAILED_RESOLVE_REFILL_PER_SEC).min(FAILED_RESOLVE_BURST);
            self.last_refill = now;
        }
    }

    fn allow(&mut self, now: Instant) -> bool {
        self.refill(now);
        self.tokens >= 1.0
    }

    fn record_failure(&mut self, now: Instant) {
        self.refill(now);
        self.tokens = (self.tokens - 1.0).max(0.0);
    }
}

type BlobGenKey = (BlobId, u64);

#[derive(Clone, Copy, Debug)]
struct HeldGenCharge {
    job_bytes: u64,
    tenant_bytes: u64,
}

/// What one job has been handed: `bytes` only grows, `blobs` tracks the currently-live blob IDs
/// already paid for (cleared on eviction/detach so a replacement generation is charged again),
/// and `held_gens` tracks every distinct `(BlobId, generation)` this job has opened (including
/// unlinked/detached files) along with its job and tenant costs so tenant refcounts stay accurate
/// across late registration, tenant migration, and [`super::PagerCache::release_job`].
#[derive(Default)]
pub(super) struct JobCharge {
    blobs: HashSet<BlobId>,
    held_gens: HashMap<BlobGenKey, HeldGenCharge>,
    pub(super) bytes: u64,
}

#[derive(Clone, Copy, Debug)]
struct TenantBlobRef {
    refcount: usize,
    charged_bytes: u64,
}

/// Per-tenant active cache accounting across all jobs belonging to a tenant.
#[derive(Default)]
pub(super) struct TenantAccounting {
    /// Distinct `(BlobId, generation)` cache files held by active jobs of this tenant.
    blobs: HashMap<BlobGenKey, TenantBlobRef>,
    /// Sum of `charged_bytes` across all entries in `blobs`.
    total_bytes: u64,
}

/// Budget denial reason returned by [`CacheState::check_budgets`] /
/// [`CacheState::charge_job_and_tenant`].
pub(super) enum BudgetDenial {
    Job {
        charged: u64,
        limit: u64,
        needed: u64,
    },
    Tenant {
        tenant_id: ProjectId,
        charged: u64,
        limit: u64,
        needed: u64,
    },
}

pub(super) struct CacheState {
    pub(super) entries: HashMap<BlobId, CachedBlobEntry>,
    pub(super) metadata: HashMap<BlobId, (BlobMetadata, Weak<Vec<u8>>)>,
    pub(super) pins: HashMap<BlobId, HashSet<JobId>>,
    pub(super) job_pins: HashMap<JobId, HashSet<BlobId>>,
    pub(super) charges: HashMap<JobId, JobCharge>,
    pub(super) job_tenants: HashMap<JobId, ProjectId>,
    pub(super) tenants: HashMap<ProjectId, TenantAccounting>,
    pub(super) failure_limiters: HashMap<JobId, FailureLimiter>,
    pub(super) active_fetches: HashMap<BlobId, usize>,
    pub(super) held: HashSet<BlobId>,
    /// Jobs handed a descriptor to a blob's current file without a shared `flock`, because a
    /// holder had taken the exclusive one: eviction cannot see those, so it keeps the blob until
    /// they are released.
    pub(super) unlocked: HashMap<BlobId, HashSet<JobId>>,
    pub(super) accounted_bytes: u64,
    pub(super) lru_clock: u64,
    pub(super) evictions: u64,
    pub(super) evicted_bytes: u64,
}

impl CacheState {
    pub(super) fn new() -> Self {
        Self {
            entries: HashMap::new(),
            metadata: HashMap::new(),
            pins: HashMap::new(),
            job_pins: HashMap::new(),
            charges: HashMap::new(),
            job_tenants: HashMap::new(),
            tenants: HashMap::new(),
            failure_limiters: HashMap::new(),
            active_fetches: HashMap::new(),
            held: HashSet::new(),
            unlocked: HashMap::new(),
            accounted_bytes: 0,
            lru_clock: 0,
            evictions: 0,
            evicted_bytes: 0,
        }
    }

    #[cfg(debug_assertions)]
    pub(super) fn debug_assert_accounting_invariants(&self) {
        let mut expected_refs: HashMap<(ProjectId, BlobGenKey), usize> = HashMap::new();
        for (&job_id, charge) in &self.charges {
            let sum: u64 = charge.held_gens.values().map(|h| h.job_bytes).sum();
            debug_assert_eq!(charge.bytes, sum, "job charge bytes mismatch");
            if let Some(&tenant_id) = self.job_tenants.get(&job_id) {
                for &key in charge.held_gens.keys() {
                    *expected_refs.entry((tenant_id, key)).or_insert(0) += 1;
                }
            }
        }
        let mut actual_ref_entries = 0usize;
        for (&tenant_id, tenant) in &self.tenants {
            debug_assert!(
                !tenant.blobs.is_empty(),
                "empty TenantAccounting should be removed"
            );
            let mut sum = 0u64;
            for (&key, tref) in &tenant.blobs {
                actual_ref_entries += 1;
                debug_assert!(tref.refcount > 0, "zero-refcount TenantBlobRef leaked");
                let expected = expected_refs.get(&(tenant_id, key)).copied().unwrap_or(0);
                debug_assert_eq!(
                    tref.refcount, expected,
                    "TenantBlobRef refcount mismatch for tenant {tenant_id} key {key:?}"
                );
                sum = sum.saturating_add(tref.charged_bytes);
            }
            debug_assert_eq!(tenant.total_bytes, sum, "tenant total_bytes mismatch");
        }
        debug_assert_eq!(
            actual_ref_entries,
            expected_refs.len(),
            "missing TenantBlobRef entry for registered job held_gens"
        );
    }

    pub(super) fn register_job_tenant(
        &mut self,
        job_id: JobId,
        tenant_id: ProjectId,
        accounting_mode: CacheAccountingMode,
    ) {
        match self.job_tenants.get(&job_id).copied() {
            Some(prev_tenant) if prev_tenant == tenant_id => return,
            Some(prev_tenant) => {
                // Migrate any already-held generations from `prev_tenant` to `tenant_id`,
                // preserving the exact `charged_bytes` recorded on `prev_tenant` (handles
                // `FullBlob`, `PresentUnits`, and detached/evicted generations uniformly).
                if let Some(charge) = self.charges.get(&job_id) {
                    let prev_blobs = self.tenants.get(&prev_tenant).map(|t| &t.blobs);
                    let held_costs: Vec<(BlobGenKey, u64)> = charge
                        .held_gens
                        .iter()
                        .map(|(&key, &held)| {
                            let exact_cost = prev_blobs
                                .and_then(|blobs| blobs.get(&key))
                                .map_or(held.tenant_bytes, |tref| tref.charged_bytes);
                            (key, exact_cost)
                        })
                        .collect();
                    for &(key, _) in &held_costs {
                        self.release_tenant_ref(prev_tenant, key);
                    }
                    self.job_tenants.insert(job_id, tenant_id);
                    for (key, cost) in held_costs {
                        self.acquire_tenant_ref(tenant_id, key, cost);
                    }
                    #[cfg(debug_assertions)]
                    self.debug_assert_accounting_invariants();
                    return;
                }
            }
            None => {
                // Late registration: if `job_id` already resolved blobs before being associated
                // with `tenant_id`, acquire tenant refs for all its `held_gens` so a later
                // `release_job` never undercounts or prematurely refunds shared refs.
                self.job_tenants.insert(job_id, tenant_id);
                if let Some(charge) = self.charges.get(&job_id) {
                    let held_costs: Vec<(BlobGenKey, u64)> = charge
                        .held_gens
                        .iter()
                        .map(|(&key, &held)| {
                            let live_entry =
                                self.entries.get(&key.0).filter(|e| e.generation == key.1);
                            let cost = match (accounting_mode, live_entry) {
                                (CacheAccountingMode::FullBlob, Some(e)) => e.presence.total_len,
                                (CacheAccountingMode::PresentUnits, Some(e)) => {
                                    e.presence.committed_bytes().max(held.tenant_bytes)
                                }
                                (_, None) => held.tenant_bytes,
                            };
                            (key, cost)
                        })
                        .collect();
                    for (key, cost) in held_costs {
                        self.acquire_tenant_ref(tenant_id, key, cost);
                    }
                    #[cfg(debug_assertions)]
                    self.debug_assert_accounting_invariants();
                }
                return;
            }
        }
        self.job_tenants.insert(job_id, tenant_id);
        #[cfg(debug_assertions)]
        self.debug_assert_accounting_invariants();
    }

    pub(super) fn acquire_tenant_ref(
        &mut self,
        tenant_id: ProjectId,
        key: BlobGenKey,
        target_bytes: u64,
    ) {
        let tenant = self.tenants.entry(tenant_id).or_default();
        match tenant.blobs.get_mut(&key) {
            Some(tref) => {
                tref.refcount += 1;
                if target_bytes > tref.charged_bytes {
                    let diff = target_bytes - tref.charged_bytes;
                    tref.charged_bytes = target_bytes;
                    tenant.total_bytes = tenant.total_bytes.saturating_add(diff);
                }
            }
            None => {
                tenant.blobs.insert(
                    key,
                    TenantBlobRef {
                        refcount: 1,
                        charged_bytes: target_bytes,
                    },
                );
                tenant.total_bytes = tenant.total_bytes.saturating_add(target_bytes);
            }
        }
    }

    pub(super) fn release_tenant_ref(&mut self, tenant_id: ProjectId, key: BlobGenKey) {
        let remove_tenant = if let Some(tenant) = self.tenants.get_mut(&tenant_id) {
            if let Some(tref) = tenant.blobs.get_mut(&key) {
                if tref.refcount <= 1 {
                    let charged = tref.charged_bytes;
                    tenant.blobs.remove(&key);
                    tenant.total_bytes = tenant.total_bytes.saturating_sub(charged);
                } else {
                    tref.refcount -= 1;
                }
            }
            tenant.blobs.is_empty()
        } else {
            false
        };
        if remove_tenant {
            self.tenants.remove(&tenant_id);
        }
    }

    pub(super) fn release_job_accounting(&mut self, job_id: JobId) {
        let tenant_id = self.job_tenants.remove(&job_id);
        if let Some(charge) = self.charges.remove(&job_id)
            && let Some(tid) = tenant_id
        {
            for key in charge.held_gens.into_keys() {
                self.release_tenant_ref(tid, key);
            }
        }
        #[cfg(debug_assertions)]
        self.debug_assert_accounting_invariants();
    }

    pub(super) fn tenant_bytes(&self, tenant_id: ProjectId) -> u64 {
        self.tenants.get(&tenant_id).map_or(0, |t| t.total_bytes)
    }

    pub(super) fn allow_slow_resolve(&mut self, job_id: JobId) -> bool {
        let now = Instant::now();
        self.failure_limiters
            .get_mut(&job_id)
            .is_none_or(|l| l.allow(now))
    }

    pub(super) fn record_failed_resolve(&mut self, job_id: JobId) {
        let now = Instant::now();
        self.failure_limiters
            .entry(job_id)
            .or_insert_with(FailureLimiter::new)
            .record_failure(now);
    }

    pub(super) fn next_tick(&mut self) -> u64 {
        self.lru_clock = self.lru_clock.wrapping_add(1);
        self.lru_clock
    }

    pub(super) fn is_pinned(&self, id: &BlobId) -> bool {
        self.pins.get(id).is_some_and(|set| !set.is_empty())
    }

    pub(super) fn is_fetching(&self, id: &BlobId) -> bool {
        self.active_fetches.get(id).copied().unwrap_or(0) > 0
    }

    pub(super) fn inc_active_fetch(&mut self, id: BlobId) {
        *self.active_fetches.entry(id).or_insert(0) += 1;
    }

    pub(super) fn dec_active_fetch(&mut self, id: BlobId) {
        if let Some(count) = self.active_fetches.get_mut(&id) {
            if *count <= 1 {
                self.active_fetches.remove(&id);
            } else {
                *count -= 1;
            }
        }
    }

    pub(super) fn pin_blob(&mut self, job_id: JobId, blob_id: BlobId) -> bool {
        let added = self.pins.entry(blob_id).or_default().insert(job_id);
        self.job_pins.entry(job_id).or_default().insert(blob_id);
        added
    }

    pub(super) fn unpin_blob(&mut self, job_id: JobId, blob_id: BlobId) -> bool {
        let mut removed = false;
        if let Some(holders) = self.pins.get_mut(&blob_id) {
            removed = holders.remove(&job_id);
            if holders.is_empty() {
                self.pins.remove(&blob_id);
            }
        }
        if let Some(blobs) = self.job_pins.get_mut(&job_id) {
            blobs.remove(&blob_id);
            if blobs.is_empty() {
                self.job_pins.remove(&job_id);
            }
        }
        removed
    }

    pub(super) fn release_all_pins(&mut self, job_id: JobId) {
        if let Some(blobs) = self.job_pins.remove(&job_id) {
            for blob_id in blobs {
                if let Some(holders) = self.pins.get_mut(&blob_id) {
                    holders.remove(&job_id);
                    if holders.is_empty() {
                        self.pins.remove(&blob_id);
                    }
                }
            }
        }
    }

    /// A pin is charged like a resolve, so only cached blobs that fit under `job_limit` and
    /// `tenant_limit` are pinned: one that is not cached has nothing to protect, and pinning it
    /// would make it free later.
    pub(super) fn redeclare_pins(
        &mut self,
        job_id: JobId,
        new_blobs: &[BlobId],
        unit: u64,
        accounting_mode: CacheAccountingMode,
        job_limit: u64,
        tenant_limit: Option<u64>,
    ) {
        self.release_all_pins(job_id);
        for &blob_id in new_blobs {
            let Some((generation, job_cost, tenant_cost)) =
                self.entries.get_mut(&blob_id).map(|e| {
                    self.lru_clock = self.lru_clock.wrapping_add(1);
                    e.last_access = self.lru_clock;
                    let (jc, tc) = match accounting_mode {
                        CacheAccountingMode::FullBlob => (
                            file_charge(e.presence.total_len, unit),
                            e.presence.total_len,
                        ),
                        CacheAccountingMode::PresentUnits => {
                            let present = e.presence.committed_bytes();
                            (present, present)
                        }
                    };
                    (e.generation, jc, tc)
                })
            else {
                continue;
            };
            if self
                .charge_job_and_tenant(
                    job_id,
                    blob_id,
                    generation,
                    job_cost,
                    tenant_cost,
                    job_limit,
                    tenant_limit,
                )
                .is_ok()
            {
                self.pin_blob(job_id, blob_id);
            }
        }
    }

    /// Check whether `job_id` (and its registered tenant, if any) can accommodate
    /// `(job_target_cost, tenant_target_cost)` for `(blob_id, generation)` without mutating state.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_budgets(
        &self,
        job_id: JobId,
        blob_id: &BlobId,
        generation: Option<u64>,
        job_target_cost: u64,
        tenant_target_cost: u64,
        job_limit: u64,
        tenant_limit: Option<u64>,
    ) -> Result<(), BudgetDenial> {
        let (job_charged, job_delta) = match self.charges.get(&job_id) {
            Some(c) => {
                let delta = if let Some(entry_gen) = generation {
                    if let Some(&prev) = c.held_gens.get(&(*blob_id, entry_gen)) {
                        job_target_cost.saturating_sub(prev.job_bytes)
                    } else {
                        job_target_cost
                    }
                } else if c.blobs.contains(blob_id) {
                    0
                } else {
                    job_target_cost
                };
                (c.bytes, delta)
            }
            None => (0, job_target_cost),
        };
        if job_charged
            .checked_add(job_delta)
            .is_none_or(|b| b > job_limit)
        {
            return Err(BudgetDenial::Job {
                charged: job_charged,
                limit: job_limit,
                needed: job_delta,
            });
        }

        if let Some(t_limit) = tenant_limit
            && let Some(&tenant_id) = self.job_tenants.get(&job_id)
        {
            let (tenant_charged, tenant_delta) = match self.tenants.get(&tenant_id) {
                Some(t) => {
                    let delta = if let Some(entry_gen) = generation {
                        if let Some(tref) = t.blobs.get(&(*blob_id, entry_gen)) {
                            tenant_target_cost.saturating_sub(tref.charged_bytes)
                        } else {
                            tenant_target_cost
                        }
                    } else {
                        tenant_target_cost
                    };
                    (t.total_bytes, delta)
                }
                None => (0, tenant_target_cost),
            };
            if tenant_charged
                .checked_add(tenant_delta)
                .is_none_or(|b| b > t_limit)
            {
                return Err(BudgetDenial::Tenant {
                    tenant_id,
                    charged: tenant_charged,
                    limit: t_limit,
                    needed: tenant_delta,
                });
            }
        }

        Ok(())
    }

    /// Atomically validate and commit both per-job and per-tenant budget charges for
    /// `(blob_id, generation)`. If either budget would be exceeded, neither is modified.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn charge_job_and_tenant(
        &mut self,
        job_id: JobId,
        blob_id: BlobId,
        generation: u64,
        job_target_cost: u64,
        tenant_target_cost: u64,
        job_limit: u64,
        tenant_limit: Option<u64>,
    ) -> Result<(), BudgetDenial> {
        self.check_budgets(
            job_id,
            &blob_id,
            Some(generation),
            job_target_cost,
            tenant_target_cost,
            job_limit,
            tenant_limit,
        )?;

        let key = (blob_id, generation);
        let charge = self.charges.entry(job_id).or_default();
        charge.blobs.insert(blob_id);
        let newly_held_by_job = match charge.held_gens.get_mut(&key) {
            Some(prev) => {
                if job_target_cost > prev.job_bytes {
                    let diff = job_target_cost - prev.job_bytes;
                    prev.job_bytes = job_target_cost;
                    charge.bytes = charge.bytes.saturating_add(diff);
                }
                if tenant_target_cost > prev.tenant_bytes {
                    prev.tenant_bytes = tenant_target_cost;
                }
                false
            }
            None => {
                charge.held_gens.insert(
                    key,
                    HeldGenCharge {
                        job_bytes: job_target_cost,
                        tenant_bytes: tenant_target_cost,
                    },
                );
                charge.bytes = charge.bytes.saturating_add(job_target_cost);
                true
            }
        };

        if let Some(&tenant_id) = self.job_tenants.get(&job_id) {
            if newly_held_by_job {
                self.acquire_tenant_ref(tenant_id, key, tenant_target_cost);
            } else if let Some(tenant) = self.tenants.get_mut(&tenant_id)
                && let Some(tref) = tenant.blobs.get_mut(&key)
                && tenant_target_cost > tref.charged_bytes
            {
                let diff = tenant_target_cost - tref.charged_bytes;
                tref.charged_bytes = tenant_target_cost;
                tenant.total_bytes = tenant.total_bytes.saturating_add(diff);
            }
        }

        #[cfg(debug_assertions)]
        self.debug_assert_accounting_invariants();
        Ok(())
    }

    /// `blob_id`'s cache file is gone: whoever was handed it may still hold it, so they stay
    /// charged (both in `held_gens` and in `tenants`) and pay again for its successor.
    pub(super) fn file_gone(&mut self, blob_id: &BlobId) {
        for charge in self.charges.values_mut() {
            charge.blobs.remove(blob_id);
        }
        self.unlocked.remove(blob_id);
    }

    /// Record that `job_id` was handed `blob_id`'s file without the shared `flock`.
    pub(super) fn note_unlocked(&mut self, job_id: Option<JobId>, blob_id: BlobId) {
        if let Some(job_id) = job_id {
            self.unlocked.entry(blob_id).or_default().insert(job_id);
        }
    }
}
