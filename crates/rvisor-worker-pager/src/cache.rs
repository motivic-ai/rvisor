//! Sparse host blob cache, trustless range verification, in-flight fetch deduplication,
//! pin-aware LRU eviction, and restart recovery.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(not(unix))]
use std::io::{Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, Codec, DEFAULT_FILL_UNIT, DEFAULT_LEAF_SIZE,
    FRAMED_MAGIC, FramedHeader, LeafManifest, LocalDirStore, MIN_LEAF_SIZE, MemoryStore, S3Store,
    TieredStore, decode_framed_header, decode_framed_leaf, hex_encode,
};
use rvisor_protocol::{JobId, TenantId};

use crate::error::{ErrorCode, PagerError};
use crate::presence::{
    PresenceRecord, check_or_reset_boot_marker, cleanup_tmp_files, format_blob_filename,
    parse_blob_filename, stage_file, write_file_atomic,
};

/// Backing store trait used by `rvisor-worker-pager`.
///
/// Extends [`BlobStore`] with optional [`LeafManifest`] sidecar lookup and persistence so the
/// pager can verify ranged fetch units without downloading whole blobs and without trusting
/// digests supplied by wardens.
pub trait PagerBlobStore: BlobStore {
    /// Fetch an optional [`LeafManifest`] sidecar for `id`.
    ///
    /// Returning `Ok(None)` tells the pager to probe for an `RVFB` framed header or derive the
    /// manifest directly from the blob. Every returned manifest is cryptographically verified
    /// against `id` before use.
    fn get_leaf_manifest_sidecar(&self, id: &BlobId) -> Result<Option<LeafManifest>, BlobError> {
        let _ = id;
        Ok(None)
    }

    /// Persist a verified [`LeafManifest`] sidecar beside `id` when supported by the backend.
    fn put_leaf_manifest_sidecar(
        &self,
        id: &BlobId,
        manifest: &LeafManifest,
    ) -> Result<(), BlobError> {
        let _ = (id, manifest);
        Ok(())
    }
}

impl PagerBlobStore for LocalDirStore {
    fn get_leaf_manifest_sidecar(&self, id: &BlobId) -> Result<Option<LeafManifest>, BlobError> {
        let _alg = id.tag.algorithm()?;
        let path = self.root().join("lm").join(format!(
            "{}-{}.lm",
            id.tag.class().key_prefix(),
            hex_encode(&id.digest)
        ));
        match fs::read(&path) {
            Ok(bytes) => {
                let manifest = LeafManifest::decode(&bytes)?;
                manifest.verify_id(id)?;
                Ok(Some(manifest))
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(BlobError::Io(err)),
        }
    }

    fn put_leaf_manifest_sidecar(
        &self,
        id: &BlobId,
        manifest: &LeafManifest,
    ) -> Result<(), BlobError> {
        self.put_leaf_manifest(id, manifest)
    }
}

impl PagerBlobStore for MemoryStore {
    fn get_leaf_manifest_sidecar(&self, id: &BlobId) -> Result<Option<LeafManifest>, BlobError> {
        match self.get_leaf_manifest(id) {
            Ok(m) => Ok(Some(m)),
            Err(BlobError::NotFound(_)) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn put_leaf_manifest_sidecar(
        &self,
        id: &BlobId,
        manifest: &LeafManifest,
    ) -> Result<(), BlobError> {
        self.put_leaf_manifest(id, manifest)
    }
}

impl PagerBlobStore for S3Store {
    fn get_leaf_manifest_sidecar(&self, id: &BlobId) -> Result<Option<LeafManifest>, BlobError> {
        match self.get_leaf_manifest(id) {
            Ok(m) => Ok(Some(m)),
            Err(BlobError::NotFound(_)) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn put_leaf_manifest_sidecar(
        &self,
        id: &BlobId,
        manifest: &LeafManifest,
    ) -> Result<(), BlobError> {
        self.put_leaf_manifest(id, manifest)
    }
}

impl PagerBlobStore for TieredStore {}

/// Adapter wrapping any plain [`BlobStore`] as a [`PagerBlobStore`] without sidecars.
#[derive(Debug)]
pub struct PlainBlobStore<S>(pub S);

impl<S: BlobStore> BlobStore for PlainBlobStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.0.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.0.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.0.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.0.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.0.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.0.list(class)
    }
}

impl<S: BlobStore> PagerBlobStore for PlainBlobStore<S> {}

impl<T: PagerBlobStore + ?Sized> PagerBlobStore for Arc<T> {
    fn get_leaf_manifest_sidecar(&self, id: &BlobId) -> Result<Option<LeafManifest>, BlobError> {
        (**self).get_leaf_manifest_sidecar(id)
    }

    fn put_leaf_manifest_sidecar(
        &self,
        id: &BlobId,
        manifest: &LeafManifest,
    ) -> Result<(), BlobError> {
        (**self).put_leaf_manifest_sidecar(id, manifest)
    }
}

/// Cryptographic range verification strategy used by [`PagerCache`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum VerifyMode {
    /// Verify every fetched leaf against the validated [`LeafManifest`] BEFORE writing to the
    /// sparse cache file or committing its presence bit (default).
    #[default]
    Eager,
    /// Write fetched units immediately and verify leaves asynchronously on a background thread.
    /// A late mismatch triggers the configured failure callback with every job pinning the blob
    /// and quarantines the cached file.
    Lazy,
    /// Skip per-leaf SHA-256 verification for trusted backing tiers (still validates lengths and
    /// `RVFB` container headers).
    SkipTrusted,
}

/// How [`PagerCache`] charges cached blobs against per-job (`max_job_bytes`) and per-tenant
/// (`max_tenant_bytes`) budgets.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum CacheAccountingMode {
    /// Charge each distinct `(BlobId, generation)` by its full blob size ([`file_charge`] for
    /// per-job accounting, `total_len` for per-tenant accounting) regardless of how many fetch
    /// units are materialized (default; conservative upper bound).
    #[default]
    FullBlob,
    /// Charge each distinct `(BlobId, generation)` incrementally by its actual materialized fetch
    /// units (`present_units * unit_size`, capped at `total_len`). Enables large sparse restores
    /// to fit inside tight per-job and per-tenant budgets while charging newly faulted units as
    /// they arrive.
    ///
    /// **Trade-off (blob-level presence tracking):** Because presence is tracked per cached
    /// `(BlobId, generation)` rather than per-job unit sets, if two tenants share the same cached
    /// blob and one tenant faults additional units, another tenant's subsequent resolves of that
    /// blob observe the larger `committed_bytes()` and may be charged for (or rejected with
    /// [`PagerError::QuotaExceeded`] on) those additional units under a tight `max_job_bytes` /
    /// `max_tenant_bytes` budget.
    PresentUnits,
}

/// Callback invoked in [`VerifyMode::Lazy`] if a background verification fails.
pub type LazyVerifyFailureHook = Arc<dyn Fn(BlobId, Vec<JobId>) + Send + Sync>;

/// Configuration for [`PagerCache`].
#[derive(Clone)]
pub struct CacheConfig {
    /// Root directory for host cache files (`blobs/`, `presence/`, `manifests/`, `ext/`, `boot_id`).
    pub cache_dir: PathBuf,
    /// Strict byte budget for committed fetch units across unpinned + cached blobs.
    pub max_cache_bytes: u64,
    /// Most bytes of cache files one job may be handed over its whole life (`None`: as much as
    /// `max_cache_bytes`, so each job can add at most one budget's worth of disk past it).
    ///
    /// In [`CacheAccountingMode::FullBlob`] (default), each distinct cache file a job pins or is
    /// handed a descriptor for costs [`file_charge`] of its blob's full length, however little of
    /// it is read. A descriptor keeps its whole file on disk whatever the budget says, and the
    /// pager cannot see one being closed (the `flock` is advisory), so nothing is refunded until
    /// [`PagerCache::release_job`]. A blob larger than the bound, or a job whose distinct blobs
    /// over its life (a file evicted and fetched again counts again) add up to more, is refused:
    /// size the bound, or the budget, for the largest guest the worker places. Jobs sharing a blob
    /// are each charged all of it.
    pub max_job_bytes: Option<u64>,
    /// Optional per-tenant byte budget across all active jobs of a tenant (`None` = unlimited).
    ///
    /// Distinct `(BlobId, generation)` cache files held by multiple active jobs of the same tenant
    /// (e.g. a warm pool) are reference-counted and charged **once** to that tenant, not once per
    /// job. If a file is evicted or detached while a job still holds its open descriptor, the
    /// tenant charge for that `(BlobId, generation)` remains accounted until the last job of that
    /// tenant holding it calls [`PagerCache::release_job`].
    pub max_tenant_bytes: Option<u64>,
    /// Accounting mode for per-job and per-tenant cache budgets (default
    /// [`CacheAccountingMode::FullBlob`]).
    pub accounting_mode: CacheAccountingMode,
    /// What one miss reads from upstream, in bytes counted from byte zero of the blob (default
    /// [`DEFAULT_FILL_UNIT`], one blob at the default packing cap).
    /// Must be a non-zero multiple of each fetched blob's `LeafManifest.leaf_size`.
    pub fetch_unit_bytes: usize,
    /// Cryptographic leaf verification mode.
    pub verify_mode: VerifyMode,
    /// Optional host boot-ID override (useful for deterministic reboot-discard tests).
    pub boot_id_override: Option<String>,
    /// Optional hook notified when [`VerifyMode::Lazy`] detects a late digest mismatch.
    pub lazy_verify_failure_hook: Option<LazyVerifyFailureHook>,
}

impl fmt::Debug for CacheConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CacheConfig")
            .field("cache_dir", &self.cache_dir)
            .field("max_cache_bytes", &self.max_cache_bytes)
            .field("max_job_bytes", &self.max_job_bytes)
            .field("max_tenant_bytes", &self.max_tenant_bytes)
            .field("accounting_mode", &self.accounting_mode)
            .field("fetch_unit_bytes", &self.fetch_unit_bytes)
            .field("verify_mode", &self.verify_mode)
            .field("boot_id_override", &self.boot_id_override)
            .field(
                "lazy_verify_failure_hook",
                &self.lazy_verify_failure_hook.is_some(),
            )
            .finish()
    }
}

/// Two filesystem blocks, for the `.pres` and `.lm` sidecars every cached blob has. Past one
/// block they grow with the blob by under 0.06% (32 bytes per 64 KiB leaf, one bit per unit).
const SIDECAR_CHARGE: u64 = 8 * 1024;

/// The step a job's charge for one cache file is rounded up to. It is not the fill unit: a file
/// holds at most its blob's length whatever a fill reads.
pub const JOB_CHARGE_UNIT: u64 = 256 * 1024;

/// What one cache file of a `total_len` blob costs a job against [`CacheConfig::max_job_bytes`]
/// when rounded up to whole `unit`s (the cache uses [`JOB_CHARGE_UNIT`]), at least one, plus
/// [`SIDECAR_CHARGE`], so tiny blobs cannot pin files, inodes and map entries for free.
pub fn file_charge(total_len: u64, unit: u64) -> u64 {
    total_len
        .div_ceil(unit)
        .max(1)
        .saturating_mul(unit)
        .saturating_add(SIDECAR_CHARGE)
}

impl CacheConfig {
    /// The effective [`CacheConfig::max_job_bytes`].
    pub fn job_limit(&self) -> u64 {
        self.max_job_bytes.unwrap_or(self.max_cache_bytes)
    }

    /// Create a default [`CacheConfig`] under `cache_dir` (256 MiB budget, one-blob fill units,
    /// [`VerifyMode::Eager`]).
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            cache_dir: cache_dir.into(),
            max_cache_bytes: 256 * 1024 * 1024,
            max_job_bytes: None,
            max_tenant_bytes: None,
            accounting_mode: CacheAccountingMode::FullBlob,
            fetch_unit_bytes: DEFAULT_FILL_UNIT,
            verify_mode: VerifyMode::Eager,
            boot_id_override: None,
            lazy_verify_failure_hook: None,
        }
    }

    /// Validate cache configuration invariants.
    pub fn validate(&self) -> Result<(), PagerError> {
        if self.fetch_unit_bytes == 0
            || !self.fetch_unit_bytes.is_multiple_of(MIN_LEAF_SIZE as usize)
            || u32::try_from(self.fetch_unit_bytes).is_err()
        {
            return Err(PagerError::InvalidConfig(format!(
                "fetch_unit_bytes ({}) must be a non-zero u32 multiple of MIN_LEAF_SIZE ({MIN_LEAF_SIZE})",
                self.fetch_unit_bytes
            )));
        }
        Ok(())
    }
}

/// Resolved blob range returned by [`PagerCache::resolve`].
#[derive(Debug)]
pub struct ResolvedBlobRange {
    /// Read-only file handle referring to the shared host sparse cache file.
    pub file: File,
    /// Starting byte offset of the present fetch-unit span (`<= requested offset`).
    pub present_offset: u64,
    /// Length in bytes of the contiguous present fetch-unit span.
    pub present_len: u64,
    /// Total uncompressed byte length of the blob.
    pub total_len: u64,
}

/// Point-in-time metrics snapshot for [`PagerCache`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CacheStats {
    pub cached_blobs: usize,
    pub pinned_blobs: usize,
    pub accounted_bytes: u64,
    pub max_cache_bytes: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub inflight_coalesced: u64,
    pub upstream_fetches: u64,
    pub upstream_bytes_fetched: u64,
    pub verify_failures: u64,
    pub lazy_verify_failures: u64,
    pub evictions: u64,
    pub evicted_bytes: u64,
    /// Unpinned blobs the last eviction pass skipped because a descriptor still holds them.
    pub held_blobs: usize,
    pub held_bytes: u64,
    /// Resolves refused because they would take a job past `max_job_bytes` or a tenant past
    /// `max_tenant_bytes` (or exceed the failed-resolve rate limit).
    pub quota_denials: u64,
    /// Resolves refused specifically because they would take a tenant past `max_tenant_bytes`.
    pub tenant_budget_rejections: u64,
    /// Number of tenants currently holding at least one accounted blob generation.
    pub active_tenants: usize,
    /// Blobs whose verified metadata (manifest, length, layout) the daemon keeps in memory.
    pub metadata_entries: usize,
    pub recovered_blobs: usize,
    pub recovered_units: u64,
    pub boot_cache_discarded: bool,
}

#[derive(Clone, Debug)]
enum BackingLayout {
    Raw,
    Framed(Arc<FramedHeader>),
}

#[derive(Clone, Debug)]
struct BlobMetadata {
    manifest: Option<Arc<LeafManifest>>,
    total_len: u64,
    layout: BackingLayout,
}

struct CachedBlobEntry {
    path: PathBuf,
    presence_path: PathBuf,
    presence: PresenceRecord,
    committed_bytes: u64,
    last_access: u64,
    /// The tick the entry was made at: another value means another file.
    generation: u64,
    /// Per-blob lock serializing `.pres` atomic writes across concurrent fetch units of the same blob.
    persist_lock: Arc<Mutex<()>>,
}

/// Maximum times a resolve or unit write retries when its cache file is replaced or leased
/// underneath it before giving up.
const MAX_RESOLVE_RETRIES: usize = 8;

/// Per-job burst and refill rate for failed slow resolves reaching upstream.
const FAILED_RESOLVE_BURST: f64 = 8.0;
const FAILED_RESOLVE_REFILL_PER_SEC: f64 = 1.0;

struct FailureLimiter {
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
/// across late registration, tenant migration, and [`PagerCache::release_job`].
#[derive(Default)]
struct JobCharge {
    blobs: HashSet<BlobId>,
    held_gens: HashMap<BlobGenKey, HeldGenCharge>,
    bytes: u64,
}

#[derive(Clone, Copy, Debug)]
struct TenantBlobRef {
    refcount: usize,
    charged_bytes: u64,
}

/// Per-tenant active cache accounting across all jobs belonging to a tenant.
#[derive(Default)]
struct TenantAccounting {
    /// Distinct `(BlobId, generation)` cache files held by active jobs of this tenant.
    blobs: HashMap<BlobGenKey, TenantBlobRef>,
    /// Sum of `charged_bytes` across all entries in `blobs`.
    total_bytes: u64,
}

/// Budget denial reason returned by [`CacheState::check_budgets`] /
/// [`CacheState::charge_job_and_tenant`].
enum BudgetDenial {
    Job {
        charged: u64,
        limit: u64,
        needed: u64,
    },
    Tenant {
        tenant_id: TenantId,
        charged: u64,
        limit: u64,
        needed: u64,
    },
}

struct CacheState {
    entries: HashMap<BlobId, CachedBlobEntry>,
    metadata: HashMap<BlobId, (BlobMetadata, Weak<Vec<u8>>)>,
    pins: HashMap<BlobId, HashSet<JobId>>,
    job_pins: HashMap<JobId, HashSet<BlobId>>,
    charges: HashMap<JobId, JobCharge>,
    job_tenants: HashMap<JobId, TenantId>,
    tenants: HashMap<TenantId, TenantAccounting>,
    failure_limiters: HashMap<JobId, FailureLimiter>,
    active_fetches: HashMap<BlobId, usize>,
    held: HashSet<BlobId>,
    /// Jobs handed a descriptor to a blob's current file without a shared `flock`, because a
    /// holder had taken the exclusive one: eviction cannot see those, so it keeps the blob until
    /// they are released.
    unlocked: HashMap<BlobId, HashSet<JobId>>,
    accounted_bytes: u64,
    lru_clock: u64,
    evictions: u64,
    evicted_bytes: u64,
}

impl CacheState {
    fn new() -> Self {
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
    fn debug_assert_accounting_invariants(&self) {
        let mut expected_refs: HashMap<(TenantId, BlobGenKey), usize> = HashMap::new();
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

    fn register_job_tenant(
        &mut self,
        job_id: JobId,
        tenant_id: TenantId,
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

    fn acquire_tenant_ref(&mut self, tenant_id: TenantId, key: BlobGenKey, target_bytes: u64) {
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

    fn release_tenant_ref(&mut self, tenant_id: TenantId, key: BlobGenKey) {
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

    fn release_job_accounting(&mut self, job_id: JobId) {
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

    fn tenant_bytes(&self, tenant_id: TenantId) -> u64 {
        self.tenants.get(&tenant_id).map_or(0, |t| t.total_bytes)
    }

    fn allow_slow_resolve(&mut self, job_id: JobId) -> bool {
        let now = Instant::now();
        self.failure_limiters
            .get_mut(&job_id)
            .is_none_or(|l| l.allow(now))
    }

    fn record_failed_resolve(&mut self, job_id: JobId) {
        let now = Instant::now();
        self.failure_limiters
            .entry(job_id)
            .or_insert_with(FailureLimiter::new)
            .record_failure(now);
    }

    fn next_tick(&mut self) -> u64 {
        self.lru_clock = self.lru_clock.wrapping_add(1);
        self.lru_clock
    }

    fn is_pinned(&self, id: &BlobId) -> bool {
        self.pins.get(id).is_some_and(|set| !set.is_empty())
    }

    fn is_fetching(&self, id: &BlobId) -> bool {
        self.active_fetches.get(id).copied().unwrap_or(0) > 0
    }

    fn inc_active_fetch(&mut self, id: BlobId) {
        *self.active_fetches.entry(id).or_insert(0) += 1;
    }

    fn dec_active_fetch(&mut self, id: BlobId) {
        if let Some(count) = self.active_fetches.get_mut(&id) {
            if *count <= 1 {
                self.active_fetches.remove(&id);
            } else {
                *count -= 1;
            }
        }
    }

    fn pin_blob(&mut self, job_id: JobId, blob_id: BlobId) -> bool {
        let added = self.pins.entry(blob_id).or_default().insert(job_id);
        self.job_pins.entry(job_id).or_default().insert(blob_id);
        added
    }

    fn unpin_blob(&mut self, job_id: JobId, blob_id: BlobId) -> bool {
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

    fn release_all_pins(&mut self, job_id: JobId) {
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
    fn redeclare_pins(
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
    fn check_budgets(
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
    fn charge_job_and_tenant(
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
    fn file_gone(&mut self, blob_id: &BlobId) {
        for charge in self.charges.values_mut() {
            charge.blobs.remove(blob_id);
        }
        self.unlocked.remove(blob_id);
    }

    /// Record that `job_id` was handed `blob_id`'s file without the shared `flock`.
    fn note_unlocked(&mut self, job_id: Option<JobId>, blob_id: BlobId) {
        if let Some(job_id) = job_id {
            self.unlocked.entry(blob_id).or_default().insert(job_id);
        }
    }
}

struct InflightOp<T> {
    state: Mutex<InflightState<T>>,
    cv: Condvar,
}

enum InflightState<T> {
    Running,
    Done(Result<T, (ErrorCode, String)>),
}

impl<T> InflightOp<T> {
    fn new() -> Self {
        Self {
            state: Mutex::new(InflightState::Running),
            cv: Condvar::new(),
        }
    }

    fn wait(&self) -> Result<T, PagerError>
    where
        T: Clone,
    {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &*guard {
                InflightState::Running => {
                    guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
                InflightState::Done(Ok(val)) => return Ok(val.clone()),
                InflightState::Done(Err((code, msg))) => {
                    return Err(PagerError::from_wire(*code, msg.clone()));
                }
            }
        }
    }

    fn complete(&self, res: Result<T, (ErrorCode, String)>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *guard = InflightState::Done(res);
        self.cv.notify_all();
    }
}

struct LazyVerifyTask {
    blob_id: BlobId,
    unit_offset: u64,
    bytes: Vec<u8>,
    manifest: Arc<LeafManifest>,
}

struct LazyVerifierQueue {
    tasks: VecDeque<LazyVerifyTask>,
    in_flight: usize,
    shutdown: bool,
}

struct LazyVerifier {
    queue: Arc<(Mutex<LazyVerifierQueue>, Condvar)>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl LazyVerifier {
    fn spawn(
        state: Arc<Mutex<CacheState>>,
        manifests_dir: PathBuf,
        lazy_verify_failures: Arc<AtomicU64>,
        verify_failures: Arc<AtomicU64>,
        hook: Option<LazyVerifyFailureHook>,
    ) -> Self {
        let queue = Arc::new((
            Mutex::new(LazyVerifierQueue {
                tasks: VecDeque::new(),
                in_flight: 0,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let q = Arc::clone(&queue);
        let handle = thread::Builder::new()
            .name("pager-lazy-verify".into())
            .spawn(move || {
                lazy_verify_loop(
                    q,
                    state,
                    manifests_dir,
                    lazy_verify_failures,
                    verify_failures,
                    hook,
                );
            })
            .expect("spawn pager lazy verifier thread");
        Self {
            queue,
            thread: Mutex::new(Some(handle)),
        }
    }

    fn enqueue(&self, task: LazyVerifyTask) {
        let (lock, cv) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.shutdown {
            guard.tasks.push_back(task);
            cv.notify_one();
        }
    }

    fn flush(&self) {
        let (lock, cv) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.tasks.is_empty() || guard.in_flight > 0 {
            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn shutdown(&self) {
        let (lock, cv) = &*self.queue;
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            cv.notify_all();
        }
        if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

fn lazy_verify_loop(
    queue: Arc<(Mutex<LazyVerifierQueue>, Condvar)>,
    state: Arc<Mutex<CacheState>>,
    manifests_dir: PathBuf,
    lazy_verify_failures: Arc<AtomicU64>,
    verify_failures: Arc<AtomicU64>,
    hook: Option<LazyVerifyFailureHook>,
) {
    let (lock, cv) = &*queue;
    loop {
        let task = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(t) = guard.tasks.pop_front() {
                    guard.in_flight += 1;
                    break Some(t);
                }
                if guard.shutdown {
                    break None;
                }
                guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        };

        let Some(task) = task else {
            break;
        };

        if task
            .manifest
            .verify_range(task.unit_offset, &task.bytes)
            .is_err()
        {
            lazy_verify_failures.fetch_add(1, Ordering::Relaxed);
            verify_failures.fetch_add(1, Ordering::Relaxed);

            let affected_jobs = quarantine(&state, &manifests_dir, &task.blob_id);
            if let Some(cb) = &hook {
                cb(task.blob_id, affected_jobs);
            }
        }

        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.in_flight -= 1;
        if guard.tasks.is_empty() && guard.in_flight == 0 {
            cv.notify_all();
        }
    }
}

/// Drop a blob that failed lazy verification from the cache, returning the jobs pinning it.
fn quarantine(state: &Mutex<CacheState>, manifests_dir: &Path, blob_id: &BlobId) -> Vec<JobId> {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let jobs: Vec<JobId> = guard
        .pins
        .get(blob_id)
        .map(|set| set.iter().copied().collect())
        .unwrap_or_default();
    if let Some(entry) = guard.entries.remove(blob_id) {
        guard.accounted_bytes = guard.accounted_bytes.saturating_sub(entry.committed_bytes);
        guard.file_gone(blob_id);
        // Remove the presence record first, matching `select_evictions_locked`, and unlink under
        // the state lock so a concurrent resolver cannot open or lose a replacement inode.
        let _ = fs::remove_file(&entry.presence_path);
        let _ = fs::remove_file(&entry.path);
    }
    if let Ok(stem) = format_blob_filename(blob_id) {
        let _ = fs::remove_file(manifests_dir.join(format!("{stem}.lm")));
    }
    guard.metadata.remove(blob_id);
    jobs
}

/// Where a unit test can act in the middle of a resolve.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    /// A resolver opened a cache file and has not yet checked it is still the current one.
    Opened,
    /// A resolver saw every unit it needs present and has not yet opened the cache file.
    Present,
    /// A unit was written into a cache file and is not yet recorded.
    Written,
    /// The presence bitmap is ready to rename into place.
    PresenceStaged,
}

#[cfg(test)]
type StepHook = Box<dyn FnMut(Step) + Send>;

// Only resolvers sharing the cold metadata load own the GET buffer. The metadata cache
// keeps a weak reference so arrivals during the commit can also use it.
type LoadedMetadata = (BlobMetadata, Option<Arc<Vec<u8>>>);
type InflightMetaMap = Mutex<HashMap<BlobId, Arc<InflightOp<LoadedMetadata>>>>;
type InflightUnitMap = Mutex<HashMap<(BlobId, u32), Arc<InflightOp<()>>>>;

struct FastHitInfo {
    total_len: u64,
    present_bytes: u64,
    unit_range: Option<(u32, u32)>,
    all_present: bool,
    path: PathBuf,
    generation: u64,
}

/// Host sparse blob cache with trustless range verification, in-flight fetch deduplication,
/// pin-aware LRU eviction, and restart-surviving presence records.
pub struct PagerCache {
    config: CacheConfig,
    store: Arc<dyn PagerBlobStore>,
    blobs_dir: PathBuf,
    presence_dir: PathBuf,
    manifests_dir: PathBuf,
    state: Arc<Mutex<CacheState>>,
    inflight_meta: InflightMetaMap,
    inflight_units: InflightUnitMap,
    lazy_verifier: Option<LazyVerifier>,
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
    quota_denials: AtomicU64,
    tenant_budget_rejections: AtomicU64,
    inflight_coalesced: AtomicU64,
    upstream_fetches: AtomicU64,
    upstream_bytes_fetched: AtomicU64,
    verify_failures: Arc<AtomicU64>,
    lazy_verify_failures: Arc<AtomicU64>,
    recovered_blobs: usize,
    recovered_units: u64,
    boot_cache_discarded: bool,
    shutting_down: AtomicBool,
    _dir_lock: File,
    #[cfg(test)]
    step_hook: Mutex<Option<StepHook>>,
}

impl fmt::Debug for PagerCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PagerCache")
            .field("config", &self.config)
            .field("stats", &self.stats())
            .finish()
    }
}

impl Drop for PagerCache {
    fn drop(&mut self) {
        self.shutting_down.store(true, Ordering::Release);
        if let Some(verifier) = &self.lazy_verifier {
            verifier.shutdown();
        }
    }
}

impl PagerCache {
    /// Open or recover a [`PagerCache`] at `config.cache_dir` backed by `store`.
    pub fn open(config: CacheConfig, store: Arc<dyn PagerBlobStore>) -> Result<Self, PagerError> {
        config.validate()?;
        fs::create_dir_all(&config.cache_dir)?;
        let dir_lock = lock_cache_dir(&config.cache_dir)?;
        let boot_cache_discarded =
            check_or_reset_boot_marker(&config.cache_dir, config.boot_id_override.as_deref())?;

        let blobs_dir = config.cache_dir.join("blobs");
        let presence_dir = config.cache_dir.join("presence");
        let manifests_dir = config.cache_dir.join("manifests");
        fs::create_dir_all(&blobs_dir)?;
        fs::create_dir_all(&presence_dir)?;
        fs::create_dir_all(&manifests_dir)?;

        // Remove any half-written `.tmp-*` staging files from an interrupted prior run.
        cleanup_tmp_files(&blobs_dir)?;
        cleanup_tmp_files(&presence_dir)?;
        cleanup_tmp_files(&manifests_dir)?;

        let mut initial_state = CacheState::new();
        let (recovered_blobs, recovered_units) = recover_from_disk(
            &blobs_dir,
            &presence_dir,
            &manifests_dir,
            config.fetch_unit_bytes as u32,
            &mut initial_state,
        )?;

        let state = Arc::new(Mutex::new(initial_state));
        let verify_failures = Arc::new(AtomicU64::new(0));
        let lazy_verify_failures = Arc::new(AtomicU64::new(0));

        let lazy_verifier = if config.verify_mode == VerifyMode::Lazy {
            Some(LazyVerifier::spawn(
                Arc::clone(&state),
                manifests_dir.clone(),
                Arc::clone(&lazy_verify_failures),
                Arc::clone(&verify_failures),
                config.lazy_verify_failure_hook.clone(),
            ))
        } else {
            None
        };

        let cache = Self {
            config,
            store,
            blobs_dir,
            presence_dir,
            manifests_dir,
            state,
            inflight_meta: Mutex::new(HashMap::new()),
            inflight_units: Mutex::new(HashMap::new()),
            lazy_verifier,
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            quota_denials: AtomicU64::new(0),
            tenant_budget_rejections: AtomicU64::new(0),
            inflight_coalesced: AtomicU64::new(0),
            upstream_fetches: AtomicU64::new(0),
            upstream_bytes_fetched: AtomicU64::new(0),
            verify_failures,
            lazy_verify_failures,
            recovered_blobs,
            recovered_units,
            boot_cache_discarded,
            shutting_down: AtomicBool::new(false),
            _dir_lock: dir_lock,
            #[cfg(test)]
            step_hook: Mutex::new(None),
        };
        cache.evict_to_budget();
        Ok(cache)
    }

    /// The hook is out of its slot while it runs, so it may itself resolve.
    #[cfg(test)]
    fn step(&self, step: Step) {
        let hook = self.step_hook.lock().unwrap().take();
        if let Some(mut hook) = hook {
            hook(step);
            self.step_hook.lock().unwrap().get_or_insert(hook);
        }
    }

    #[cfg(not(test))]
    fn step(&self, _: Step) {}

    /// Return the cache configuration.
    pub fn config(&self) -> &CacheConfig {
        &self.config
    }

    /// Return the backing store.
    pub fn store(&self) -> &Arc<dyn PagerBlobStore> {
        &self.store
    }

    /// Path to the sparse host cache file for `blob_id`.
    pub fn blob_file_path(&self, blob_id: &BlobId) -> Result<PathBuf, PagerError> {
        let stem = format_blob_filename(blob_id)?;
        Ok(self.blobs_dir.join(stem))
    }

    /// Path to the persisted unit-presence bitmap file for `blob_id`.
    pub fn presence_file_path(&self, blob_id: &BlobId) -> Result<PathBuf, PagerError> {
        let stem = format_blob_filename(blob_id)?;
        Ok(self.presence_dir.join(format!("{stem}.pres")))
    }

    /// Path to the persisted cached leaf-manifest file for `blob_id`.
    pub fn manifest_file_path(&self, blob_id: &BlobId) -> Result<PathBuf, PagerError> {
        let stem = format_blob_filename(blob_id)?;
        Ok(self.manifests_dir.join(format!("{stem}.lm")))
    }

    /// Resolve `[offset, offset + len)` of `blob_id` on behalf of `job_id`, pinning the blob for
    /// `job_id`, fetching & verifying any missing fetch units on demand, and returning a read-only
    /// file handle to the shared host sparse file.
    pub fn resolve(
        &self,
        job_id: JobId,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedBlobRange, PagerError> {
        self.resolve_internal(Some(job_id), blob_id, offset, len)
    }

    /// Query the first contiguous present fetch-unit span of `blob_id` intersecting
    /// `[offset, offset + len)` WITHOUT triggering any upstream metadata or data fetch.
    ///
    /// Returns `Ok(None)` if `blob_id` is not cached or has no present unit in
    /// `[offset, offset + len)` (without pinning `blob_id` or charging budgets). When at least
    /// one unit is present, pins `blob_id` for `job_id`, enforces per-job and per-tenant budgets,
    /// and returns a shared read-only descriptor to the sparse cache file. An empty range names
    /// the unit at its offset and, at the end of the blob, the last unit, as in a resolve.
    pub fn query_present(
        &self,
        job_id: JobId,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<Option<ResolvedBlobRange>, PagerError> {
        let _alg = blob_id
            .tag
            .algorithm()
            .map_err(|e| PagerError::InvalidRequest(format!("invalid BlobId tag: {e}")))?;
        let unit_bytes = self.config.fetch_unit_bytes as u64;

        for _attempt in 0..MAX_RESOLVE_RETRIES {
            let hit = {
                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(entry) = guard.entries.get(&blob_id) else {
                    return Ok(None);
                };
                let total_len = entry.presence.total_len;
                let Some((first, last)) = compute_unit_range(offset, len, total_len, unit_bytes)?
                else {
                    return Ok(None);
                };
                let Some(start_u) = (first..=last).find(|&u| entry.presence.is_present(u)) else {
                    return Ok(None);
                };
                let mut end_u = start_u;
                while end_u < last && entry.presence.is_present(end_u + 1) {
                    end_u += 1;
                }
                let present_bytes = entry.presence.committed_bytes();
                let (job_cost, tenant_cost) = self.compute_costs(total_len, present_bytes);
                if let Err(denial) = guard.check_budgets(
                    job_id,
                    &blob_id,
                    Some(entry.generation),
                    job_cost,
                    tenant_cost,
                    self.config.job_limit(),
                    self.config.max_tenant_bytes,
                ) {
                    return Err(self.budget_denial_error(job_id, denial));
                }
                (
                    total_len,
                    (start_u, end_u),
                    entry.path.clone(),
                    entry.generation,
                )
            };

            let (total_len, span_units, path, generation) = hit;
            let opened = open_shared(&path);
            self.step(Step::Opened);
            if let Err(ref err) = opened
                && err.kind() == ErrorKind::WouldBlock
            {
                self.detach_leased_file(&blob_id, Some(generation));
                continue;
            }
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(present_bytes) = guard
                .entries
                .get(&blob_id)
                .filter(|e| e.generation == generation)
                .map(|e| e.presence.committed_bytes())
            else {
                continue;
            };
            let (file, locked) = opened?;
            let (job_cost, tenant_cost) = self.compute_costs(total_len, present_bytes);
            self.charge_job_and_tenant(
                &mut guard,
                job_id,
                blob_id,
                generation,
                job_cost,
                tenant_cost,
            )?;
            guard.pin_blob(job_id, blob_id);
            let tick = guard.next_tick();
            if let Some(entry) = guard.entries.get_mut(&blob_id) {
                entry.last_access = tick;
            }
            if !locked {
                guard.note_unlocked(Some(job_id), blob_id);
            }
            drop(guard);

            self.cache_hits.fetch_add(1, Ordering::Relaxed);
            let (present_offset, present_len) =
                compute_present_span(Some(span_units), unit_bytes, total_len);
            return Ok(Some(ResolvedBlobRange {
                file,
                present_offset,
                present_len,
                total_len,
            }));
        }

        Err(PagerError::Io(std::io::Error::other(
            "cache file was replaced repeatedly during query_present",
        )))
    }

    /// Prefetch `[offset, offset + len)` of `blob_id` into the cache without permanently pinning
    /// the blob to any sandbox.
    pub fn prefetch_range(&self, blob_id: BlobId, offset: u64, len: u64) -> Result<(), PagerError> {
        let _ = self.resolve_internal(None, blob_id, offset, len)?;
        Ok(())
    }

    /// Return the configured per-tenant byte budget, if any.
    pub fn max_tenant_bytes(&self) -> Option<u64> {
        self.config.max_tenant_bytes
    }

    /// Return the configured [`CacheAccountingMode`].
    pub fn accounting_mode(&self) -> CacheAccountingMode {
        self.config.accounting_mode
    }

    /// Register the authoritative owning [`TenantId`] for `job_id`.
    ///
    /// Called when a sandbox is registered with the pager so `PagerCache` can enforce
    /// `max_tenant_bytes` with per-tenant `(BlobId, generation)` reference counting. Idempotent
    /// on re-registration for the same tenant; cleaned up on [`Self::release_job`].
    pub fn register_job_tenant(&self, job_id: JobId, tenant_id: TenantId) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.register_job_tenant(job_id, tenant_id, self.config.accounting_mode);
    }

    /// Return the total cache bytes currently accounted to `tenant_id` across all active jobs of
    /// that tenant (deduplicated per distinct `(BlobId, generation)`).
    pub fn tenant_bytes(&self, tenant_id: TenantId) -> u64 {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.tenant_bytes(tenant_id)
    }

    /// Return the number of tenants currently holding at least one accounted blob generation.
    pub fn active_tenants(&self) -> usize {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.tenants.len()
    }

    fn compute_costs(&self, total_len: u64, present_bytes: u64) -> (u64, u64) {
        match self.config.accounting_mode {
            CacheAccountingMode::FullBlob => (file_charge(total_len, JOB_CHARGE_UNIT), total_len),
            CacheAccountingMode::PresentUnits => (present_bytes, present_bytes),
        }
    }

    fn resolve_internal(
        &self,
        pin_for: Option<JobId>,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedBlobRange, PagerError> {
        let _alg = blob_id
            .tag
            .algorithm()
            .map_err(|e| PagerError::InvalidRequest(format!("invalid BlobId tag: {e}")))?;
        let unit_bytes = self.config.fetch_unit_bytes as u64;

        for _attempt in 0..MAX_RESOLVE_RETRIES {
            // Fast path: blob is already present in cache and all requested units are committed!
            let fast_hit = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(hit) = check_fast_hit(&guard, &blob_id, offset, len, unit_bytes)?
                    && hit.all_present
                {
                    if let Some(job_id) = pin_for {
                        let (job_cost, tenant_cost) =
                            self.compute_costs(hit.total_len, hit.present_bytes);
                        if let Err(denial) = guard.check_budgets(
                            job_id,
                            &blob_id,
                            Some(hit.generation),
                            job_cost,
                            tenant_cost,
                            self.config.job_limit(),
                            self.config.max_tenant_bytes,
                        ) {
                            return Err(self.budget_denial_error(job_id, denial));
                        }
                    }
                    Some(hit)
                } else {
                    // A job that cannot afford even the smallest file is refused before any
                    // upstream metadata fetch.
                    if let Some(job_id) = pin_for {
                        if self.config.accounting_mode == CacheAccountingMode::FullBlob {
                            let min_job_cost = file_charge(0, JOB_CHARGE_UNIT);
                            let existing_gen = guard.entries.get(&blob_id).map(|e| e.generation);
                            if let Err(denial) = guard.check_budgets(
                                job_id,
                                &blob_id,
                                existing_gen,
                                min_job_cost,
                                0,
                                self.config.job_limit(),
                                self.config.max_tenant_bytes,
                            ) {
                                return Err(self.budget_denial_error(job_id, denial));
                            }
                        }
                        if !guard.allow_slow_resolve(job_id) {
                            self.quota_denials.fetch_add(1, Ordering::Relaxed);
                            return Err(PagerError::QuotaExceeded(format!(
                                "job {job_id:?} exceeded failed-resolve upstream rate limit"
                            )));
                        }
                    }
                    None
                }
            };

            if let Some(hit) = fast_hit {
                // Opened outside the lock; the same generation afterwards proves the descriptor
                // is the file just verified, and a replaced or leased one is resolved again.
                let opened = open_shared(&hit.path);
                self.step(Step::Opened);
                if let Err(ref err) = opened
                    && err.kind() == ErrorKind::WouldBlock
                {
                    self.detach_leased_file(&blob_id, Some(hit.generation));
                    continue;
                }
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(present_bytes) = guard
                    .entries
                    .get(&blob_id)
                    .filter(|e| e.generation == hit.generation)
                    .map(|e| e.presence.committed_bytes())
                else {
                    continue;
                };
                let (file, locked) = opened?;
                if let Some(job_id) = pin_for {
                    let (job_cost, tenant_cost) = self.compute_costs(hit.total_len, present_bytes);
                    self.charge_job_and_tenant(
                        &mut guard,
                        job_id,
                        blob_id,
                        hit.generation,
                        job_cost,
                        tenant_cost,
                    )?;
                    guard.pin_blob(job_id, blob_id);
                }
                let tick = guard.next_tick();
                if let Some(entry) = guard.entries.get_mut(&blob_id) {
                    entry.last_access = tick;
                }
                if !locked {
                    guard.note_unlocked(pin_for, blob_id);
                }
                drop(guard);

                self.cache_hits.fetch_add(1, Ordering::Relaxed);
                let (present_offset, present_len) =
                    compute_present_span(hit.unit_range, unit_bytes, hit.total_len);
                return Ok(ResolvedBlobRange {
                    file,
                    present_offset,
                    present_len,
                    total_len: hit.total_len,
                });
            }

            return self
                .resolve_slow(pin_for, blob_id, offset, len)
                .inspect_err(|_| {
                    if let Some(job_id) = pin_for {
                        self.state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .record_failed_resolve(job_id);
                    }
                    self.forget_uncached(&blob_id);
                });
        }

        Err(PagerError::Io(std::io::Error::other(
            "cache file was replaced repeatedly during resolve",
        )))
    }

    /// Detach a cached file whose open hit `WouldBlock` (another job holds a file lease on it),
    /// unlinking the path under the state lock (`unlink(2)` never waits for a lease) so existing
    /// holders keep their unlinked inode while subsequent resolves allocate a fresh file.
    fn detach_leased_file(&self, blob_id: &BlobId, expected_gen: Option<u64>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.entries.get(blob_id).map(|e| e.generation) != expected_gen {
            return;
        }
        if let Some(entry) = guard.entries.remove(blob_id) {
            guard.accounted_bytes = guard.accounted_bytes.saturating_sub(entry.committed_bytes);
            guard.file_gone(blob_id);
            let _ = fs::remove_file(&entry.presence_path);
            let _ = fs::remove_file(&entry.path);
        } else if let Ok(blob_path) = self.blob_file_path(blob_id) {
            let _ = fs::remove_file(&blob_path);
        }
    }

    /// A failed resolve leaves no metadata or `.lm` behind for a blob nobody caches or fetches,
    /// so failures cannot grow daemon state that no charge pays for.
    fn forget_uncached(&self, blob_id: &BlobId) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.entries.contains_key(blob_id) || guard.is_fetching(blob_id) {
            return;
        }
        guard.metadata.remove(blob_id);
        if let Ok(lm_path) = self.manifest_file_path(blob_id) {
            let _ = fs::remove_file(lm_path);
        }
    }

    fn resolve_slow(
        &self,
        pin_for: Option<JobId>,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedBlobRange, PagerError> {
        let unit_bytes = self.config.fetch_unit_bytes as u64;
        let loaded = self.ensure_metadata(blob_id)?;
        let meta = &loaded.0;
        let total_len = meta.total_len;

        if let Some(manifest) = &meta.manifest {
            let leaf_size = manifest.leaf_size as usize;
            if !self.config.fetch_unit_bytes.is_multiple_of(leaf_size) {
                return Err(PagerError::InvalidConfig(format!(
                    "fetch_unit_bytes ({}) is not a multiple of blob leaf_size ({leaf_size})",
                    self.config.fetch_unit_bytes
                )));
            }
        }

        let unit_range = compute_unit_range(offset, len, total_len, unit_bytes)?;
        let blob_path = self.blob_file_path(&blob_id)?;
        let presence_path = self.presence_file_path(&blob_id)?;

        // Register an active fetch hold (and provisional pin) so eviction cannot touch this blob
        // while we fetch units. Automatically cleaned up on error/panic via RAII guard.
        // Like the fast path, check budgets upfront and take the actual charge inside
        // `open_for_checked` once the final generation is stably opened, so a mid-resolve detach
        // or quarantine cannot leave `charge.bytes` incremented without `blob_id` in `charge.blobs`.
        let already_pinned = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(job) = pin_for {
                let existing_gen = guard.entries.get(&blob_id).map(|e| e.generation);
                let target_present = match self.config.accounting_mode {
                    CacheAccountingMode::FullBlob => 0,
                    CacheAccountingMode::PresentUnits => estimate_present_units_target(
                        &guard, &blob_id, unit_range, total_len, unit_bytes,
                    ),
                };
                let (job_cost, tenant_cost) = self.compute_costs(total_len, target_present);
                if let Err(denial) = guard.check_budgets(
                    job,
                    &blob_id,
                    existing_gen,
                    job_cost,
                    tenant_cost,
                    self.config.job_limit(),
                    self.config.max_tenant_bytes,
                ) {
                    return Err(self.budget_denial_error(job, denial));
                }
            }
            let prev_pinned = pin_for
                .is_some_and(|job| guard.pins.get(&blob_id).is_some_and(|s| s.contains(&job)));
            guard.inc_active_fetch(blob_id);
            if let Some(job) = pin_for {
                guard.pin_blob(job, blob_id);
            }
            prev_pinned
        };

        let mut fetch_hold = ActiveFetchGuard {
            state: &self.state,
            blob_id,
            pin_to_rollback: if already_pinned { None } else { pin_for },
            armed: true,
        };

        // Handle zero-length blobs cleanly.
        if total_len == 0 {
            for _attempt in 0..MAX_RESOLVE_RETRIES {
                self.ensure_empty_blob_entry(&blob_id, &blob_path, &presence_path)?;
                if let Some(file) =
                    self.open_for_checked(pin_for, blob_id, total_len, &blob_path, None)?
                {
                    fetch_hold.commit();
                    return Ok(ResolvedBlobRange {
                        file,
                        present_offset: 0,
                        present_len: 0,
                        total_len: 0,
                    });
                }
            }
            return Err(PagerError::Io(std::io::Error::other(
                "cache file was replaced repeatedly during resolve",
            )));
        }

        let (first_unit, last_unit) = unit_range.expect("non-empty blob has unit range");
        for _attempt in 0..MAX_RESOLVE_RETRIES {
            for unit_idx in first_unit..=last_unit {
                let already_present = {
                    let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let present = guard
                        .entries
                        .get(&blob_id)
                        .is_some_and(|e| e.presence.is_present(unit_idx));
                    if present {
                        let tick = guard.next_tick();
                        if let Some(e) = guard.entries.get_mut(&blob_id) {
                            e.last_access = tick;
                        }
                    }
                    present
                };
                if already_present {
                    self.cache_hits.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                self.cache_misses.fetch_add(1, Ordering::Relaxed);
                self.fetch_and_commit_unit(blob_id, &loaded, unit_idx, &blob_path, &presence_path)?;
            }

            // Touch LRU and take the generation on which all requested units are present, so a
            // detach/quarantine mid-loop or before the open re-fetches into the new file.
            let present_gen = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let tick = guard.next_tick();
                guard.entries.get_mut(&blob_id).and_then(|entry| {
                    entry.last_access = tick;
                    (first_unit..=last_unit)
                        .all(|u| entry.presence.is_present(u))
                        .then_some(entry.generation)
                })
            };
            if present_gen.is_none() {
                continue;
            }
            self.step(Step::Present);
            if let Some(file) =
                self.open_for_checked(pin_for, blob_id, total_len, &blob_path, present_gen)?
            {
                fetch_hold.commit();
                let (present_offset, present_len) =
                    compute_present_span(unit_range, unit_bytes, total_len);
                return Ok(ResolvedBlobRange {
                    file,
                    present_offset,
                    present_len,
                    total_len,
                });
            }
        }
        Err(PagerError::Io(std::io::Error::other(
            "cache file was replaced repeatedly during resolve",
        )))
    }

    /// [`open_shared`] for a resolver holding a fetch hold, verifying the entry's generation across
    /// the open, charging `pin_for` once the file is stably opened, and detaching on `WouldBlock`
    /// (write lease). Returns `Ok(None)` when the caller should retry on the replacement file.
    /// `seen_gen` is the generation whose units the caller found present; `None` takes the
    /// current one, for a caller that reports no span.
    fn open_for_checked(
        &self,
        pin_for: Option<JobId>,
        blob_id: BlobId,
        total_len: u64,
        path: &Path,
        seen_gen: Option<u64>,
    ) -> Result<Option<File>, PagerError> {
        let expected_gen = seen_gen.or_else(|| {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.entries.get(&blob_id).map(|e| e.generation)
        });
        let Some(expected_gen) = expected_gen else {
            return Ok(None);
        };
        let opened = open_shared(path);
        self.step(Step::Opened);
        if let Err(ref err) = opened
            && err.kind() == ErrorKind::WouldBlock
        {
            self.detach_leased_file(&blob_id, Some(expected_gen));
            return Ok(None);
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(present_bytes) = guard
            .entries
            .get(&blob_id)
            .filter(|e| e.generation == expected_gen)
            .map(|e| e.presence.committed_bytes())
        else {
            return Ok(None);
        };
        let (file, locked) = opened?;
        if let Some(job_id) = pin_for {
            let (job_cost, tenant_cost) = self.compute_costs(total_len, present_bytes);
            self.charge_job_and_tenant(
                &mut guard,
                job_id,
                blob_id,
                expected_gen,
                job_cost,
                tenant_cost,
            )?;
        }
        if !locked {
            guard.note_unlocked(pin_for, blob_id);
        }
        Ok(Some(file))
    }

    /// Unpin `blob_id` for `job_id`, triggering LRU eviction if the cache currently exceeds
    /// `max_cache_bytes`.
    pub fn unpin_blob(&self, job_id: JobId, blob_id: BlobId) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.unpin_blob(job_id, blob_id);
        let evicted = self.select_evictions_locked(&mut guard, true);
        drop(guard);
        drop(evicted);
    }

    /// Release ALL pins held by `job_id` (e.g. when that sandbox's ring session disconnects),
    /// triggering LRU eviction if the cache currently exceeds `max_cache_bytes`.
    pub fn release_all_pins(&self, job_id: JobId) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.release_all_pins(job_id);
        let evicted = self.select_evictions_locked(&mut guard, true);
        drop(guard);
        drop(evicted);
    }

    /// Forget `job_id`: release its pins, its `max_job_bytes` charge, and decrement its tenant
    /// refcounts (refunding `max_tenant_bytes` for any `(BlobId, generation)` whose last active
    /// job in that tenant has now exited). For when the job is gone and its descriptors with it;
    /// a ring session ending proves neither, so that only releases the pins.
    pub fn release_job(&self, job_id: JobId) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.release_all_pins(job_id);
        guard.release_job_accounting(job_id);
        guard.failure_limiters.remove(&job_id);
        guard.unlocked.retain(|_, jobs| {
            jobs.remove(&job_id);
            !jobs.is_empty()
        });
        let evicted = self.select_evictions_locked(&mut guard, true);
        drop(guard);
        drop(evicted);
    }

    /// Bytes of cache files charged to `job_id` against `max_job_bytes`.
    pub fn job_charged_bytes(&self, job_id: JobId) -> u64 {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.charges.get(&job_id).map_or(0, |c| c.bytes)
    }

    fn charge_job_and_tenant(
        &self,
        state: &mut CacheState,
        job_id: JobId,
        blob_id: BlobId,
        generation: u64,
        job_target_cost: u64,
        tenant_target_cost: u64,
    ) -> Result<(), PagerError> {
        state
            .charge_job_and_tenant(
                job_id,
                blob_id,
                generation,
                job_target_cost,
                tenant_target_cost,
                self.config.job_limit(),
                self.config.max_tenant_bytes,
            )
            .map_err(|denial| self.budget_denial_error(job_id, denial))
    }

    fn budget_denial_error(&self, job_id: JobId, denial: BudgetDenial) -> PagerError {
        self.quota_denials.fetch_add(1, Ordering::Relaxed);
        match denial {
            BudgetDenial::Job {
                charged,
                limit,
                needed,
            } => PagerError::QuotaExceeded(format!(
                "job {job_id:?} was charged {charged} of {limit} bytes for its life and asked for {needed} more"
            )),
            BudgetDenial::Tenant {
                tenant_id,
                charged,
                limit,
                needed,
            } => {
                self.tenant_budget_rejections
                    .fetch_add(1, Ordering::Relaxed);
                PagerError::QuotaExceeded(format!(
                    "tenant {tenant_id} was charged {charged} of {limit} bytes and asked for {needed} more (job {job_id:?})"
                ))
            }
        }
    }

    /// Replace `job_id`'s pin set with those of `blobs` that are cached and fit under its
    /// `max_job_bytes` and `max_tenant_bytes` (called after a pager daemon restart).
    pub fn redeclare_pins(&self, job_id: JobId, blobs: &[BlobId]) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.redeclare_pins(
            job_id,
            blobs,
            JOB_CHARGE_UNIT,
            self.config.accounting_mode,
            self.config.job_limit(),
            self.config.max_tenant_bytes,
        );
        let evicted = self.select_evictions_locked(&mut guard, true);
        drop(guard);
        drop(evicted);
    }

    /// Explicitly evict unpinned blobs until `accounted_bytes <= max_cache_bytes` (or no unpinned
    /// blobs remain).
    pub fn evict_to_budget(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let evicted = self.select_evictions_locked(&mut guard, true);
        drop(guard);
        drop(evicted);
    }

    /// Return whether `blob_id` is currently pinned by at least one sandbox.
    pub fn is_pinned(&self, blob_id: &BlobId) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_pinned(blob_id)
    }

    /// Return whether `blob_id` is currently present in the cache directory map.
    pub fn contains_blob(&self, blob_id: &BlobId) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .contains_key(blob_id)
    }

    /// Return whether fetch unit `unit_idx` of `blob_id` is currently committed in cache.
    pub fn is_unit_present(&self, blob_id: &BlobId, unit_idx: u32) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .get(blob_id)
            .is_some_and(|e| e.presence.is_present(unit_idx))
    }

    /// Block until all pending [`VerifyMode::Lazy`] background verification tasks complete.
    pub fn flush_lazy_verifications(&self) {
        if let Some(verifier) = &self.lazy_verifier {
            verifier.flush();
        }
    }

    /// Return a snapshot of cache counters and budget usage.
    pub fn stats(&self) -> CacheStats {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let held: Vec<&CachedBlobEntry> = guard
            .held
            .iter()
            .filter_map(|id| guard.entries.get(id))
            .collect();
        CacheStats {
            cached_blobs: guard.entries.len(),
            pinned_blobs: guard.pins.len(),
            accounted_bytes: guard.accounted_bytes,
            max_cache_bytes: self.config.max_cache_bytes,
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            cache_misses: self.cache_misses.load(Ordering::Relaxed),
            inflight_coalesced: self.inflight_coalesced.load(Ordering::Relaxed),
            upstream_fetches: self.upstream_fetches.load(Ordering::Relaxed),
            upstream_bytes_fetched: self.upstream_bytes_fetched.load(Ordering::Relaxed),
            verify_failures: self.verify_failures.load(Ordering::Relaxed),
            lazy_verify_failures: self.lazy_verify_failures.load(Ordering::Relaxed),
            evictions: guard.evictions,
            evicted_bytes: guard.evicted_bytes,
            held_blobs: held.len(),
            held_bytes: held.iter().map(|e| e.committed_bytes).sum(),
            quota_denials: self.quota_denials.load(Ordering::Relaxed),
            tenant_budget_rejections: self.tenant_budget_rejections.load(Ordering::Relaxed),
            active_tenants: guard.tenants.len(),
            metadata_entries: guard.metadata.len(),
            recovered_blobs: self.recovered_blobs,
            recovered_units: self.recovered_units,
            boot_cache_discarded: self.boot_cache_discarded,
        }
    }

    fn ensure_metadata(&self, blob_id: BlobId) -> Result<LoadedMetadata, PagerError> {
        // Deduplicate concurrent metadata/manifest loads for the same BlobId.
        let (op, is_leader) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((meta, whole)) = state.metadata.get(&blob_id) {
                return Ok((meta.clone(), whole.upgrade()));
            }
            let mut inflight = self.inflight_meta.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = inflight.get(&blob_id) {
                (Arc::clone(existing), false)
            } else {
                let op = Arc::new(InflightOp::new());
                inflight.insert(blob_id, Arc::clone(&op));
                (op, true)
            }
        };

        if !is_leader {
            return op.wait();
        }

        struct MetaCleanup<'a> {
            map: &'a InflightMetaMap,
            key: BlobId,
            op: Arc<InflightOp<LoadedMetadata>>,
            completed: bool,
        }
        impl Drop for MetaCleanup<'_> {
            fn drop(&mut self) {
                self.map
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.key);
                if !self.completed {
                    self.op.complete(Err((
                        ErrorCode::Internal,
                        "metadata fetch aborted unexpectedly".into(),
                    )));
                }
            }
        }

        let mut cleanup = MetaCleanup {
            map: &self.inflight_meta,
            key: blob_id,
            op: Arc::clone(&op),
            completed: false,
        };

        let mut whole = None;
        let result = self
            .load_metadata_from_disk_or_store(blob_id, &mut whole)
            .map(|meta| (meta, whole.map(Arc::new)));
        match &result {
            Ok((meta, whole)) => {
                self.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .metadata
                    .insert(
                        blob_id,
                        (
                            meta.clone(),
                            whole.as_ref().map(Arc::downgrade).unwrap_or_default(),
                        ),
                    );
                cleanup.op.complete(Ok((meta.clone(), whole.clone())));
                cleanup.completed = true;
            }
            Err(err) => {
                cleanup.op.complete(Err(err.to_wire()));
                cleanup.completed = true;
            }
        }
        result
    }

    fn load_metadata_from_disk_or_store(
        &self,
        blob_id: BlobId,
        whole: &mut Option<Vec<u8>>,
    ) -> Result<BlobMetadata, PagerError> {
        let lm_path = self.manifest_file_path(&blob_id)?;
        let disk_manifest = match fs::read(&lm_path) {
            Ok(bytes) => match LeafManifest::decode(&bytes) {
                Ok(m) if m.verify_id(&blob_id).is_ok() => Some(m),
                _ => {
                    let _ = fs::remove_file(&lm_path);
                    None
                }
            },
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(PagerError::Io(e)),
        };

        if let Some(manifest) = disk_manifest {
            let layout = self.detect_layout_with_manifest(&blob_id, &manifest)?;
            return Ok(BlobMetadata {
                total_len: manifest.raw_len,
                manifest: Some(Arc::new(manifest)),
                layout,
            });
        }

        // In SkipTrusted mode, try lightweight `head` + optional `RVFB` magic probe without
        // downloading the whole blob or hashing leaves.
        if self.config.verify_mode == VerifyMode::SkipTrusted {
            let head = self
                .store
                .head(&blob_id)?
                .ok_or_else(|| PagerError::NotFound(format!("blob {blob_id:?} not found")))?;
            if head.size >= 8 {
                let probe_len = head.size.min(8192) as usize;
                let prefix = self.store.get_range(&blob_id, 0, probe_len)?;
                if prefix.starts_with(&FRAMED_MAGIC)
                    && let Ok(header) = self.read_framed_header(&blob_id, prefix, head.size)
                    && header.manifest.verify_id(&blob_id).is_ok()
                {
                    return Ok(BlobMetadata {
                        total_len: header.manifest.raw_len,
                        manifest: Some(Arc::new(header.manifest.clone())),
                        layout: BackingLayout::Framed(Arc::new(header)),
                    });
                }
            }
            return Ok(BlobMetadata {
                total_len: head.size,
                manifest: None,
                layout: BackingLayout::Raw,
            });
        }

        // 1. Try sidecar manifest directly from backing store (never trusts warden!).
        match self.store.get_leaf_manifest_sidecar(&blob_id) {
            Ok(Some(manifest)) => {
                if let Err(err) = manifest.verify_id(&blob_id) {
                    self.verify_failures.fetch_add(1, Ordering::Relaxed);
                    return Err(PagerError::VerificationFailed(err.to_string()));
                }
                let _ = write_file_atomic(&self.manifests_dir, &lm_path, &manifest.encode());
                let layout = self.detect_layout_with_manifest(&blob_id, &manifest)?;
                return Ok(BlobMetadata {
                    total_len: manifest.raw_len,
                    manifest: Some(Arc::new(manifest)),
                    layout,
                });
            }
            Ok(None) => {}
            Err(err @ BlobError::BlobIdMismatch { .. })
            | Err(err @ BlobError::DigestMismatch { .. }) => {
                self.verify_failures.fetch_add(1, Ordering::Relaxed);
                return Err(PagerError::VerificationFailed(err.to_string()));
            }
            Err(err) => return Err(err.into()),
        }

        // 2. No sidecar: check head and probe for an `RVFB` framed header via ranged read.
        //    Raw content may begin with `b"RVFB"`, or be a whole frame of other bytes: only a
        //    header whose manifest gives this id is this blob's. Anything else is Step 3's.
        let head = self
            .store
            .head(&blob_id)?
            .ok_or_else(|| PagerError::NotFound(format!("blob {blob_id:?} not found")))?;
        let mut probed_whole = None;
        if head.size >= 8 {
            let probe_len = head.size.min(8192) as usize;
            let prefix = self.store.get_range(&blob_id, 0, probe_len)?;
            let prefix_is_whole = head.size <= 8192 && prefix.len() as u64 == head.size;
            if prefix.starts_with(&FRAMED_MAGIC) {
                if prefix_is_whole {
                    probed_whole = Some(prefix.clone());
                }
                if let Ok(header) = self.read_framed_header(&blob_id, prefix, head.size)
                    && header.manifest.verify_id(&blob_id).is_ok()
                {
                    let _ =
                        write_file_atomic(&self.manifests_dir, &lm_path, &header.manifest.encode());
                    return Ok(BlobMetadata {
                        total_len: header.manifest.raw_len,
                        manifest: Some(Arc::new(header.manifest.clone())),
                        layout: BackingLayout::Framed(Arc::new(header)),
                    });
                }
            } else if prefix_is_whole {
                probed_whole = Some(prefix);
            }
        }

        // 3. Fallback: raw blob without sidecar — reuse the probe bytes when they already hold
        //    the entire object, otherwise read the full blob, then derive & verify the manifest.
        let raw = match probed_whole {
            Some(bytes) => bytes,
            None => self.store.get(&blob_id)?,
        };
        let (computed_id, manifest) =
            LeafManifest::compute(blob_id.tag.class(), &raw, DEFAULT_LEAF_SIZE)?;
        if computed_id != blob_id {
            self.verify_failures.fetch_add(1, Ordering::Relaxed);
            return Err(PagerError::VerificationFailed(format!(
                "blob id mismatch deriving manifest: expected {blob_id:?}, got {computed_id:?}"
            )));
        }
        let _ = write_file_atomic(&self.manifests_dir, &lm_path, &manifest.encode());
        *whole = Some(raw);
        Ok(BlobMetadata {
            total_len: manifest.raw_len,
            manifest: Some(Arc::new(manifest)),
            layout: BackingLayout::Raw,
        })
    }

    fn detect_layout_with_manifest(
        &self,
        blob_id: &BlobId,
        manifest: &LeafManifest,
    ) -> Result<BackingLayout, PagerError> {
        let Some(head) = self.store.head(blob_id)? else {
            return Err(PagerError::NotFound(format!("blob {blob_id:?} not found")));
        };
        if head.size == manifest.raw_len {
            return Ok(BackingLayout::Raw);
        }
        if head.size >= 8 {
            let probe_len = head.size.min(8192) as usize;
            let prefix = self.store.get_range(blob_id, 0, probe_len)?;
            if prefix.starts_with(&FRAMED_MAGIC) {
                let header = self.read_framed_header(blob_id, prefix, head.size)?;
                if let Err(err) = header.manifest.verify_id(blob_id) {
                    self.verify_failures.fetch_add(1, Ordering::Relaxed);
                    return Err(PagerError::VerificationFailed(err.to_string()));
                }
                return Ok(BackingLayout::Framed(Arc::new(header)));
            }
        }
        // Stored size differs from manifest raw_len and is not a valid RVFB container.
        if self.config.verify_mode == VerifyMode::SkipTrusted {
            return Ok(BackingLayout::Raw);
        }
        self.verify_failures.fetch_add(1, Ordering::Relaxed);
        Err(PagerError::VerificationFailed(format!(
            "stored blob length {} does not match verified manifest raw_len {}",
            head.size, manifest.raw_len
        )))
    }

    fn read_framed_header(
        &self,
        blob_id: &BlobId,
        mut prefix: Vec<u8>,
        stored_len: u64,
    ) -> Result<FramedHeader, PagerError> {
        loop {
            match decode_framed_header(&prefix) {
                Err(BlobError::BufferTooShort { expected, .. })
                    if expected > prefix.len() && expected as u64 <= stored_len =>
                {
                    let longer = self.store.get_range(blob_id, 0, expected)?;
                    if longer.len() <= prefix.len() {
                        return Err(BlobError::BufferTooShort {
                            expected,
                            actual: longer.len(),
                        }
                        .into());
                    }
                    prefix = longer;
                }
                header => return Ok(header?),
            }
        }
    }

    /// Remove an uncommitted blob file we created if no entry has been recorded for `blob_id` and
    /// `blob_path` still points to the exact `(dev, ino)` we created.
    fn remove_orphan_blob_file(&self, blob_id: &BlobId, blob_path: &Path, dev: u64, ino: u64) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.entries.contains_key(blob_id)
            && fs::metadata(blob_path).is_ok_and(|m| m.dev() == dev && m.ino() == ino)
        {
            let _ = fs::remove_file(blob_path);
        }
    }

    fn ensure_empty_blob_entry(
        &self,
        blob_id: &BlobId,
        blob_path: &Path,
        presence_path: &Path,
    ) -> Result<(), PagerError> {
        for _attempt in 0..MAX_RESOLVE_RETRIES {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.entries.contains_key(blob_id) {
                return Ok(());
            }
            drop(guard);
            let opened = open_writable_nonblock(blob_path, true);
            if let Err(ref err) = opened
                && err.kind() == ErrorKind::WouldBlock
            {
                self.detach_leased_file(blob_id, None);
                continue;
            }
            let (file, created_new) = opened?;
            // A file that outlived its record (a sandbox still holds it) keeps what it had.
            if !created_new {
                file.set_len(0)?;
            }
            let meta = file.metadata()?;
            let (file_dev, file_ino) = (meta.dev(), meta.ino());
            let created_id = created_new.then_some((file_dev, file_ino));
            let presence = match PresenceRecord::new(
                *blob_id,
                self.config.fetch_unit_bytes as u32,
                0,
                file_dev,
                file_ino,
            ) {
                Ok(p) => p,
                Err(e) => {
                    drop(file);
                    if let Some((dev, ino)) = created_id {
                        self.remove_orphan_blob_file(blob_id, blob_path, dev, ino);
                    }
                    return Err(e);
                }
            };
            if let Err(e) = write_file_atomic(&self.presence_dir, presence_path, &presence.encode())
            {
                drop(file);
                if let Some((dev, ino)) = created_id {
                    self.remove_orphan_blob_file(blob_id, blob_path, dev, ino);
                }
                return Err(PagerError::Io(e));
            }
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.entries.contains_key(blob_id) {
                return Ok(());
            }
            let tick = guard.next_tick();
            guard.entries.insert(
                *blob_id,
                CachedBlobEntry {
                    path: blob_path.to_path_buf(),
                    presence_path: presence_path.to_path_buf(),
                    presence,
                    committed_bytes: 0,
                    last_access: tick,
                    generation: tick,
                    persist_lock: Arc::new(Mutex::new(())),
                },
            );
            return Ok(());
        }
        Err(PagerError::Io(std::io::Error::other(
            "empty cache file was replaced repeatedly",
        )))
    }

    fn fetch_and_commit_unit(
        &self,
        blob_id: BlobId,
        loaded: &LoadedMetadata,
        unit_idx: u32,
        blob_path: &Path,
        presence_path: &Path,
    ) -> Result<(), PagerError> {
        // Coalesce concurrent upstream fetches for identical `(blob_id, unit_idx)`.
        let key = (blob_id, unit_idx);
        let (op, is_leader) = {
            let mut inflight = self
                .inflight_units
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = inflight.get(&key) {
                self.inflight_coalesced.fetch_add(1, Ordering::Relaxed);
                (Arc::clone(existing), false)
            } else {
                let op = Arc::new(InflightOp::new());
                inflight.insert(key, Arc::clone(&op));
                (op, true)
            }
        };

        if !is_leader {
            return op.wait();
        }

        struct UnitCleanup<'a> {
            map: &'a InflightUnitMap,
            key: (BlobId, u32),
            op: Arc<InflightOp<()>>,
            completed: bool,
        }
        impl Drop for UnitCleanup<'_> {
            fn drop(&mut self) {
                self.map
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.key);
                if !self.completed {
                    self.op.complete(Err((
                        ErrorCode::Internal,
                        "unit fetch aborted unexpectedly".into(),
                    )));
                }
            }
        }

        let mut cleanup = UnitCleanup {
            map: &self.inflight_units,
            key,
            op: Arc::clone(&op),
            completed: false,
        };

        let result =
            self.leader_fetch_and_commit_unit(blob_id, loaded, unit_idx, blob_path, presence_path);
        match &result {
            Ok(()) => {
                cleanup.op.complete(Ok(()));
                cleanup.completed = true;
            }
            Err(err) => {
                cleanup.op.complete(Err(err.to_wire()));
                cleanup.completed = true;
            }
        }
        result
    }

    fn leader_fetch_and_commit_unit(
        &self,
        blob_id: BlobId,
        loaded: &LoadedMetadata,
        unit_idx: u32,
        blob_path: &Path,
        presence_path: &Path,
    ) -> Result<(), PagerError> {
        // Double-check after becoming leader in case another fetch finished just before we inserted.
        if self.is_unit_present(&blob_id, unit_idx) {
            return Ok(());
        }

        let (meta, whole) = loaded;
        let unit_size = self.config.fetch_unit_bytes as u64;
        let unit_offset = u64::from(unit_idx) * unit_size;
        let unit_end = unit_offset.saturating_add(unit_size).min(meta.total_len);
        if let Some(bytes) = whole {
            return self.commit_unit(
                blob_id,
                meta.total_len,
                unit_idx,
                &bytes[unit_offset as usize..unit_end as usize],
                blob_path,
                presence_path,
            );
        }
        let unit_len = usize::try_from(unit_end.saturating_sub(unit_offset))
            .map_err(|_| PagerError::InvalidConfig("unit_len exceeds usize".into()))?;

        // 1. Fetch raw unit bytes from backing store (handling both Raw and RVFB Framed layouts).
        let unit_bytes = match &meta.layout {
            BackingLayout::Raw => {
                self.upstream_fetches.fetch_add(1, Ordering::Relaxed);
                let bytes = self.store.get_range(&blob_id, unit_offset, unit_len)?;
                self.upstream_bytes_fetched
                    .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                if bytes.len() != unit_len {
                    self.verify_failures.fetch_add(1, Ordering::Relaxed);
                    return Err(PagerError::VerificationFailed(format!(
                        "upstream range length mismatch: expected {unit_len}, got {}",
                        bytes.len()
                    )));
                }
                if self.config.verify_mode == VerifyMode::Eager {
                    let manifest = meta.manifest.as_ref().ok_or_else(|| {
                        PagerError::VerificationFailed("missing leaf manifest".into())
                    })?;
                    if let Err(err) = manifest.verify_range(unit_offset, &bytes) {
                        self.verify_failures.fetch_add(1, Ordering::Relaxed);
                        return Err(PagerError::VerificationFailed(err.to_string()));
                    }
                }
                bytes
            }
            BackingLayout::Framed(header) => {
                let leaf_size = u64::from(header.manifest.leaf_size);
                let start_leaf = (unit_offset / leaf_size) as usize;
                let end_leaf = unit_end.div_ceil(leaf_size) as usize;
                let first_frame = header.frame(start_leaf)?;
                let last_frame = header.frame(end_leaf - 1)?;
                let span_end = last_frame
                    .offset
                    .checked_add(u64::from(last_frame.stored_len))
                    .ok_or_else(|| PagerError::Protocol("framed span overflow".into()))?;
                let span_len = usize::try_from(span_end - first_frame.offset)
                    .map_err(|_| PagerError::Protocol("framed span exceeds usize".into()))?;

                self.upstream_fetches.fetch_add(1, Ordering::Relaxed);
                let stored_span = self
                    .store
                    .get_range(&blob_id, first_frame.offset, span_len)?;
                self.upstream_bytes_fetched
                    .fetch_add(stored_span.len() as u64, Ordering::Relaxed);
                if stored_span.len() != span_len {
                    self.verify_failures.fetch_add(1, Ordering::Relaxed);
                    return Err(PagerError::VerificationFailed(format!(
                        "upstream framed range length mismatch: expected {span_len}, got {}",
                        stored_span.len()
                    )));
                }

                let mut raw_unit = Vec::with_capacity(unit_len);
                let mut unverified_raw_leaves: Vec<(usize, usize, usize)> = Vec::new();
                for leaf_idx in start_leaf..end_leaf {
                    let entry = header.frame(leaf_idx)?;
                    let rel_start = entry
                        .offset
                        .checked_sub(first_frame.offset)
                        .and_then(|v| usize::try_from(v).ok())
                        .ok_or_else(|| {
                            self.verify_failures.fetch_add(1, Ordering::Relaxed);
                            PagerError::VerificationFailed("framed leaf offset out of range".into())
                        })?;
                    let rel_end = rel_start
                        .checked_add(entry.stored_len as usize)
                        .ok_or_else(|| {
                            self.verify_failures.fetch_add(1, Ordering::Relaxed);
                            PagerError::VerificationFailed("framed leaf length overflow".into())
                        })?;
                    let frame_slice = stored_span.get(rel_start..rel_end).ok_or_else(|| {
                        self.verify_failures.fetch_add(1, Ordering::Relaxed);
                        PagerError::VerificationFailed(format!(
                            "framed leaf slice {rel_start}..{rel_end} exceeds fetched span {}",
                            stored_span.len()
                        ))
                    })?;
                    let is_raw = header.codec == Codec::None || entry.is_raw();
                    if is_raw {
                        let dst_start = raw_unit.len();
                        raw_unit.extend_from_slice(frame_slice);
                        unverified_raw_leaves.push((leaf_idx, dst_start, raw_unit.len()));
                    } else {
                        // `decode_framed_leaf` decompresses and verifies the leaf via `rvisor-blob`.
                        match decode_framed_leaf(header, leaf_idx, frame_slice) {
                            Ok(decoded) => raw_unit.extend_from_slice(&decoded),
                            Err(err) => {
                                self.verify_failures.fetch_add(1, Ordering::Relaxed);
                                return Err(PagerError::VerificationFailed(err.to_string()));
                            }
                        }
                    }
                }
                if raw_unit.len() != unit_len {
                    self.verify_failures.fetch_add(1, Ordering::Relaxed);
                    return Err(PagerError::VerificationFailed(format!(
                        "framed unit decoded length {} mismatches expected {unit_len}",
                        raw_unit.len()
                    )));
                }
                if self.config.verify_mode == VerifyMode::Eager {
                    let total_leaves = end_leaf - start_leaf;
                    if unverified_raw_leaves.len() == total_leaves {
                        if let Err(err) = header.manifest.verify_range(unit_offset, &raw_unit) {
                            self.verify_failures.fetch_add(1, Ordering::Relaxed);
                            return Err(PagerError::VerificationFailed(err.to_string()));
                        }
                    } else {
                        for (leaf_idx, start, end) in unverified_raw_leaves {
                            if let Err(err) =
                                header.manifest.verify_leaf(leaf_idx, &raw_unit[start..end])
                            {
                                self.verify_failures.fetch_add(1, Ordering::Relaxed);
                                return Err(PagerError::VerificationFailed(err.to_string()));
                            }
                        }
                    }
                }
                raw_unit
            }
        };

        self.commit_unit(
            blob_id,
            meta.total_len,
            unit_idx,
            &unit_bytes,
            blob_path,
            presence_path,
        )?;

        // 4. In Lazy mode, enqueue asynchronous verification after returning data to cache.
        if self.config.verify_mode == VerifyMode::Lazy
            && let (Some(verifier), Some(manifest)) = (&self.lazy_verifier, &meta.manifest)
        {
            verifier.enqueue(LazyVerifyTask {
                blob_id,
                unit_offset,
                bytes: unit_bytes,
                manifest: Arc::clone(manifest),
            });
        }

        Ok(())
    }

    fn commit_unit(
        &self,
        blob_id: BlobId,
        total_len: u64,
        unit_idx: u32,
        bytes: &[u8],
        blob_path: &Path,
        presence_path: &Path,
    ) -> Result<(), PagerError> {
        let unit_offset = u64::from(unit_idx) * self.config.fetch_unit_bytes as u64;
        // 2. Open/create the sparse host cache file with O_NONBLOCK (NEVER truncate existing
        //    file!), pwrite, and verify the file was not quarantined/replaced before recording it.
        let mut committed = None;
        for _attempt in 0..MAX_RESOLVE_RETRIES {
            let expected_gen = {
                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.entries.get(&blob_id).map(|e| e.generation)
            };
            let opened = open_writable_nonblock(blob_path, expected_gen.is_none());
            if let Err(ref err) = opened {
                if err.kind() == ErrorKind::WouldBlock {
                    self.detach_leased_file(&blob_id, expected_gen);
                    continue;
                }
                if expected_gen.is_some() && err.kind() == ErrorKind::NotFound {
                    continue;
                }
            }
            let (file, created_new) = opened?;
            let created_id = created_new
                .then(|| file.metadata().ok().map(|m| (m.dev(), m.ino())))
                .flatten();
            let write_res = (|| -> std::io::Result<(u64, u64, u64)> {
                let file_meta = file.metadata()?;
                if file_meta.len() != total_len {
                    file.set_len(total_len)?;
                }
                write_all_at_offset(&file, bytes, unit_offset)?;
                let after = file.metadata()?;
                Ok((disk_bytes(&after), after.dev(), after.ino()))
            })();
            let (physical, written_dev, written_ino) = match write_res {
                Ok(v) => v,
                Err(err) => {
                    drop(file);
                    if let Some((dev, ino)) = created_id {
                        self.remove_orphan_blob_file(&blob_id, blob_path, dev, ino);
                    }
                    return Err(PagerError::Io(err));
                }
            };
            self.step(Step::Written);

            // 3. Update in-memory PresenceRecord, serialize atomic `.pres` write under per-blob
            //    lock, update byte accounting, and run pin-aware LRU eviction — ONLY if `file` is
            //    still the live file at `blob_path` and was not quarantined/replaced.
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let live_matches = fs::metadata(blob_path)
                .is_ok_and(|m| m.dev() == written_dev && m.ino() == written_ino);
            let gen_matches = match expected_gen {
                Some(g) => guard.entries.get(&blob_id).map(|e| e.generation) == Some(g),
                None => !guard.entries.contains_key(&blob_id),
            };
            if !live_matches || !gen_matches {
                drop(guard);
                continue;
            }

            let tick = guard.next_tick();
            if let std::collections::hash_map::Entry::Vacant(vacant) = guard.entries.entry(blob_id)
            {
                let presence = PresenceRecord::new(
                    blob_id,
                    self.config.fetch_unit_bytes as u32,
                    total_len,
                    written_dev,
                    written_ino,
                )?;
                vacant.insert(CachedBlobEntry {
                    path: blob_path.to_path_buf(),
                    presence_path: presence_path.to_path_buf(),
                    presence,
                    committed_bytes: 0,
                    last_access: tick,
                    generation: tick,
                    persist_lock: Arc::new(Mutex::new(())),
                });
            }

            let (persist_lock, committed_gen, delta) = {
                let entry = guard
                    .entries
                    .get_mut(&blob_id)
                    .expect("entry ensured above");
                let prev_committed = entry.committed_bytes;
                entry.presence.set_present(unit_idx);
                // Account what the file occupies, including units a killed pager wrote but never
                // recorded; a sparse file only grows until it is unlinked.
                let new_committed = prev_committed
                    .max(entry.presence.committed_bytes())
                    .max(physical);
                entry.committed_bytes = new_committed;
                entry.last_access = tick;
                let delta = new_committed.saturating_sub(prev_committed);
                (Arc::clone(&entry.persist_lock), entry.generation, delta)
            };
            guard.accounted_bytes = guard.accounted_bytes.saturating_add(delta);
            let evicted = self.select_evictions_locked(&mut guard, false);
            committed = Some((persist_lock, committed_gen, evicted));
            break;
        }
        let Some((persist_lock, committed_gen, evicted)) = committed else {
            return Err(PagerError::Io(std::io::Error::other(
                "cache file was replaced repeatedly while writing unit",
            )));
        };

        // Persist `.pres` atomically under per-blob lock so concurrent units of the same blob
        // always leave the union of committed bits on disk. Skip if the entry was detached or
        // quarantined before we could persist, so we never write a stale `.pres` back onto disk.
        {
            let _pl_guard = persist_lock.lock().unwrap_or_else(|e| e.into_inner());
            // Re-encode the latest in-memory bitmap snapshot while holding `persist_lock` so an
            // earlier unit cannot overwrite a newer unit's bit!
            let latest_bytes = {
                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .entries
                    .get(&blob_id)
                    .filter(|e| e.generation == committed_gen)
                    .map(|e| e.presence.encode())
            };
            if let Some(latest_bytes) = latest_bytes {
                let record = stage_file(&self.presence_dir, &latest_bytes)?;
                self.step(Step::PresenceStaged);
                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if guard
                    .entries
                    .get(&blob_id)
                    .is_some_and(|e| e.generation == committed_gen)
                {
                    record.rename_to(presence_path)?;
                }
            }
        }

        drop(evicted);

        Ok(())
    }

    /// Evict least-recently-used blobs until the budget holds, unlinking them under the state lock
    /// so a concurrent fetch can never recreate a path that is about to be unlinked.
    ///
    /// Pinned blobs, blobs with fetches in flight, and blobs whose descriptor a sandbox still
    /// holds (its shared `flock`, which outlives a pager restart until the sandbox re-declares
    /// its pins, or a live job's descriptor handed out unlocked) are skipped: unlinking those
    /// frees nothing and the next resolve would store a second copy. The returned handles keep
    /// the last reference to each evicted inode, so the blocks are freed when the caller drops
    /// them after releasing the lock.
    ///
    /// Blobs found held are remembered in `state.held` and only probed again when `recheck_held`
    /// is set (an unpin, release, re-declare or explicit pass), so a pass run on every committed
    /// unit while holders keep the cache over budget costs no syscalls for them.
    fn select_evictions_locked(&self, state: &mut CacheState, recheck_held: bool) -> Vec<File> {
        if recheck_held {
            state.held.clear();
        }
        if state.accounted_bytes <= self.config.max_cache_bytes {
            return Vec::new();
        }
        let mut candidates: Vec<(u64, BlobId)> = state
            .entries
            .iter()
            .filter(|(id, _)| {
                !state.is_fetching(id)
                    && !state.is_pinned(id)
                    && !state.held.contains(*id)
                    && !state.unlocked.contains_key(*id)
            })
            .map(|(id, entry)| (entry.last_access, *id))
            .collect();
        candidates.sort_unstable_by_key(|&(tick, _)| tick);

        let mut evicted = Vec::new();
        for (_, victim_id) in candidates {
            if state.accounted_bytes <= self.config.max_cache_bytes {
                break;
            }
            let Ok(lock) = lock_unheld(&state.entries[&victim_id].path) else {
                state.held.insert(victim_id);
                continue;
            };

            if let Some(removed) = state.entries.remove(&victim_id) {
                state.file_gone(&victim_id);
                state.accounted_bytes = state
                    .accounted_bytes
                    .saturating_sub(removed.committed_bytes);
                state.evictions += 1;
                state.evicted_bytes = state.evicted_bytes.saturating_add(removed.committed_bytes);
                // The presence record goes first, so a pager killed mid-eviction never leaves one
                // describing a missing file.
                let _ = fs::remove_file(&removed.presence_path);
                let _ = fs::remove_file(&removed.path);
                if let Ok(lm_path) = self.manifest_file_path(&victim_id) {
                    let _ = fs::remove_file(lm_path);
                }
            }
            state.metadata.remove(&victim_id);
            evicted.extend(lock);
        }
        evicted
    }
}

struct ActiveFetchGuard<'a> {
    state: &'a Mutex<CacheState>,
    blob_id: BlobId,
    pin_to_rollback: Option<JobId>,
    armed: bool,
}

impl ActiveFetchGuard<'_> {
    fn commit(&mut self) {
        self.pin_to_rollback = None;
        self.release_active_fetch();
        self.armed = false;
    }

    fn release_active_fetch(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.dec_active_fetch(self.blob_id);
        if let Some(job_id) = self.pin_to_rollback {
            guard.unpin_blob(job_id, self.blob_id);
        }
    }
}

impl Drop for ActiveFetchGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.release_active_fetch();
        }
    }
}

fn check_fast_hit(
    state: &CacheState,
    blob_id: &BlobId,
    offset: u64,
    len: u64,
    unit_bytes: u64,
) -> Result<Option<FastHitInfo>, PagerError> {
    let Some(entry) = state.entries.get(blob_id) else {
        return Ok(None);
    };
    let total_len = entry.presence.total_len;
    let unit_range = compute_unit_range(offset, len, total_len, unit_bytes)?;
    let all_present = match unit_range {
        None => true,
        Some((first, last)) => (first..=last).all(|u| entry.presence.is_present(u)),
    };
    Ok(Some(FastHitInfo {
        total_len,
        present_bytes: entry.presence.committed_bytes(),
        unit_range,
        all_present,
        path: entry.path.clone(),
        generation: entry.generation,
    }))
}

fn estimate_present_units_target(
    state: &CacheState,
    blob_id: &BlobId,
    unit_range: Option<(u32, u32)>,
    total_len: u64,
    unit_bytes: u64,
) -> u64 {
    let entry = state.entries.get(blob_id);
    let existing_bytes = entry.map_or(0, |e| e.presence.committed_bytes());
    let Some((first, last)) = unit_range else {
        return existing_bytes;
    };
    let mut missing_bytes = 0u64;
    for u in first..=last {
        if !entry.is_some_and(|e| e.presence.is_present(u)) {
            let start = u64::from(u).saturating_mul(unit_bytes);
            let end = start.saturating_add(unit_bytes).min(total_len);
            missing_bytes = missing_bytes.saturating_add(end.saturating_sub(start));
        }
    }
    existing_bytes.saturating_add(missing_bytes).min(total_len)
}

fn compute_unit_range(
    offset: u64,
    len: u64,
    total_len: u64,
    unit_bytes: u64,
) -> Result<Option<(u32, u32)>, PagerError> {
    let end = offset.checked_add(len).ok_or(PagerError::OutOfBounds {
        offset,
        len,
        total: total_len,
    })?;
    if end > total_len {
        return Err(PagerError::OutOfBounds {
            offset,
            len,
            total: total_len,
        });
    }
    if total_len == 0 {
        return Ok(None);
    }
    if len == 0 {
        // An empty request names the unit at its offset; at the end of the blob, the last unit.
        let u = (offset.min(total_len - 1) / unit_bytes) as u32;
        return Ok(Some((u, u)));
    }
    let first_unit = (offset / unit_bytes) as u32;
    let last_unit = ((end - 1) / unit_bytes) as u32;
    Ok(Some((first_unit, last_unit)))
}

fn compute_present_span(
    unit_range: Option<(u32, u32)>,
    unit_bytes: u64,
    total_len: u64,
) -> (u64, u64) {
    match unit_range {
        None => (0, 0),
        Some((first, last)) => {
            let start = u64::from(first) * unit_bytes;
            let end = (u64::from(last) + 1)
                .saturating_mul(unit_bytes)
                .min(total_len);
            (start, end.saturating_sub(start))
        }
    }
}

fn recover_from_disk(
    blobs_dir: &Path,
    presence_dir: &Path,
    manifests_dir: &Path,
    expected_fetch_unit: u32,
    state: &mut CacheState,
) -> Result<(usize, u64), PagerError> {
    let mut recovered_blobs = 0usize;
    let mut recovered_units = 0u64;

    // 1. Scan `<cache_dir>/presence/*.pres` and validate each against its sparse blob file.
    if let Ok(entries) = fs::read_dir(presence_dir) {
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some(stem) = file_name.strip_suffix(".pres") else {
                continue;
            };
            let Some(expected_id) = parse_blob_filename(stem) else {
                let _ = fs::remove_file(&path);
                continue;
            };

            let raw = match fs::read(&path) {
                Ok(b) => b,
                Err(_) => continue,
            };
            let Ok(pres) = PresenceRecord::decode(&raw) else {
                let _ = fs::remove_file(&path);
                continue;
            };
            if pres.blob_id != expected_id {
                let _ = fs::remove_file(&path);
                continue;
            }

            let blob_path = blobs_dir.join(stem);
            let blob_meta = match fs::metadata(&blob_path) {
                Ok(m) if m.is_file() => m,
                _ => {
                    let _ = fs::remove_file(&path);
                    continue;
                }
            };
            if blob_meta.len() != pres.total_len {
                let _ = fs::remove_file(&path);
                continue;
            }
            if pres.file_dev != blob_meta.dev() || pres.file_ino != blob_meta.ino() {
                let _ = fs::remove_file(&path);
                continue;
            }

            // If fetch_unit_bytes changed across restart, keep the sparse file inode intact
            // (so any existing mapped fd stays valid) but reset presence to empty so every unit
            // is re-fetched and re-verified at the new granularity.
            let final_pres = if pres.fetch_unit_bytes == expected_fetch_unit {
                pres
            } else {
                let reset = PresenceRecord::new(
                    expected_id,
                    expected_fetch_unit,
                    pres.total_len,
                    blob_meta.dev(),
                    blob_meta.ino(),
                )?;
                let _ = write_file_atomic(presence_dir, &path, &reset.encode());
                reset
            };

            let committed = final_pres.committed_bytes().max(disk_bytes(&blob_meta));
            let present_units = u64::from(final_pres.present_unit_count());
            let tick = state.next_tick();
            state.accounted_bytes = state.accounted_bytes.saturating_add(committed);
            state.entries.insert(
                expected_id,
                CachedBlobEntry {
                    path: blob_path,
                    presence_path: path,
                    presence: final_pres,
                    committed_bytes: committed,
                    last_access: tick,
                    generation: tick,
                    persist_lock: Arc::new(Mutex::new(())),
                },
            );
            recovered_blobs += 1;
            recovered_units += present_units;
        }
    }

    // A blob file or manifest without a valid `.pres` record (a pager killed before committing its
    // first unit) holds bytes nothing accounts for, so it goes. A blob file a sandbox still holds
    // stays: unlinking it frees nothing, and keeping it lets the next resolve reuse its inode.
    let recovered =
        |name: &str| parse_blob_filename(name).is_some_and(|id| state.entries.contains_key(&id));
    for entry in fs::read_dir(blobs_dir)? {
        let path = entry?.path();
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if !recovered(name)
            && let Ok(_lock) = lock_unheld(&path)
        {
            let _ = fs::remove_file(&path);
        }
    }
    for entry in fs::read_dir(manifests_dir)? {
        let path = entry?.path();
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if !name.strip_suffix(".lm").is_some_and(recovered) {
            let _ = fs::remove_file(&path);
        }
    }

    Ok((recovered_blobs, recovered_units))
}

/// Bytes `meta`'s file occupies on disk.
fn disk_bytes(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.blocks() * 512
}

/// A blob file some descriptor from [`open_shared`] still holds open or mapped, or one whose use
/// could not be ruled out.
struct InUse;

/// Open `path` read-only without blocking on any file lease (`O_NONBLOCK` on Unix).
fn open_readonly_nonblock(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NONBLOCK);
    opts.open(path)
}

/// Open `path` read-write without blocking on any file lease (`O_NONBLOCK` on Unix).
///
/// When `create` is true, tries `create_new(true)` first and falls back to `create(true)` so
/// callers know whether this call created the inode (`created_new`). When `create` is false,
/// opens an existing file only (returning `NotFound` if it was detached or quarantined).
fn open_writable_nonblock(path: &Path, create: bool) -> std::io::Result<(File, bool)> {
    if create {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        opts.custom_flags(libc::O_NONBLOCK);
        match opts.open(path) {
            Ok(file) => return Ok((file, true)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(create).truncate(false);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NONBLOCK);
    Ok((opts.open(path)?, false))
}

/// Open `path` and take an exclusive `flock` on it, which succeeds only if no descriptor handed
/// out by [`open_shared`] (in any process, including sandboxes that outlived a pager restart)
/// still holds a lock. Opens with `O_NONBLOCK` so a same-UID job holding a write lease cannot
/// stall eviction for the kernel lease-break timeout. Only a missing file counts as not in use:
/// any other open or lock error (`WouldBlock`, `EMFILE`, `ENOLCK`, ...) proves nothing, so the
/// blob stays.
fn lock_unheld(path: &Path) -> Result<Option<File>, InUse> {
    let file = match open_readonly_nonblock(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(InUse),
    };
    file.try_lock().map_err(|_| InUse)?;
    Ok(Some(file))
}

/// Open a blob file for a resolver without blocking on a write lease (`O_NONBLOCK`) and try a
/// shared `flock` that lives as long as the descriptor or any mapping of it, so eviction can tell
/// the blob is still in use. It never waits: a job can upgrade the descriptor it was given to the
/// exclusive lock (no write access needed), and every other job's resolve would then wait for
/// ever. `false` means the descriptor is unlocked.
fn open_shared(path: &Path) -> std::io::Result<(File, bool)> {
    let file = open_readonly_nonblock(path)?;
    let locked = file.try_lock_shared().is_ok();
    Ok((file, locked))
}

/// How long [`lock_cache_dir`] waits for a held lock before it reports the directory in use.
const CACHE_DIR_LOCK_WAIT: Duration = Duration::from_secs(2);

/// Take an exclusive `flock` on `<cache_dir>/.lock` for the cache's lifetime, so a second pager
/// on the same directory fails instead of deleting the first one's in-flight files in recovery.
///
/// The lock belongs to the open file description, so it can outlive the pager that took it for
/// a moment: a child forked by another thread holds a copy of the descriptor until it execs. A
/// pager restarted on the same directory would otherwise be refused now and then, so a held lock
/// is retried for [`CACHE_DIR_LOCK_WAIT`].
fn lock_cache_dir(cache_dir: &Path) -> Result<File, PagerError> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(cache_dir.join(".lock"))?;
    let deadline = Instant::now() + CACHE_DIR_LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(PagerError::InvalidConfig(format!(
                    "cache dir {} is in use by another pager",
                    cache_dir.display()
                )));
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(PagerError::Io(e)),
        }
    }
}

#[cfg(unix)]
fn write_all_at_offset(file: &File, data: &[u8], offset: u64) -> std::io::Result<()> {
    file.write_all_at(data, offset)
}

#[cfg(not(unix))]
fn write_all_at_offset(mut file: &File, data: &[u8], offset: u64) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNIT: u64 = JOB_CHARGE_UNIT;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-pager-cache-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn cache_with_blob(dir: &TempDir, units: u64) -> (PagerCache, BlobId, Vec<u8>) {
        let data: Vec<u8> = (0..units * UNIT)
            .map(|i| (i * 7 + i / 4093) as u8)
            .collect();
        let (blob, manifest) =
            LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
        let store = MemoryStore::new();
        store.put(&blob, &data).unwrap();
        store.put_leaf_manifest(&blob, &manifest).unwrap();
        let mut cfg = CacheConfig::new(dir.0.join("cache"));
        cfg.fetch_unit_bytes = UNIT as usize;
        cfg.boot_id_override = Some("boot".into());
        (PagerCache::open(cfg, Arc::new(store)).unwrap(), blob, data)
    }

    fn on_step(cache: &PagerCache, hook: impl FnMut(Step) + Send + 'static) {
        *cache.step_hook.lock().unwrap() = Some(Box::new(hook));
    }

    /// A hook that quarantines `blob` at `at`, at most `times` times.
    fn quarantine_at(cache: &PagerCache, blob: BlobId, at: Step, mut times: usize) {
        let (state, manifests) = (Arc::clone(&cache.state), cache.manifests_dir.clone());
        on_step(cache, move |step| {
            if step == at && times > 0 {
                times -= 1;
                quarantine(&state, &manifests, &blob);
            }
        });
    }

    fn read(file: &File, offset: u64, len: u64) -> Vec<u8> {
        let mut buf = vec![0; len as usize];
        file.read_exact_at(&mut buf, offset).unwrap();
        buf
    }

    #[test]
    fn a_unit_written_into_a_quarantined_file_is_written_again() {
        let dir = TempDir::new("quarantine");
        let (cache, blob, data) = cache_with_blob(&dir, 2);
        let job = JobId::new(1, 1);
        drop(cache.resolve(job, blob, 0, 4096).unwrap());

        // Unit 1 goes into the file that is quarantined before the unit is recorded.
        quarantine_at(&cache, blob, Step::Written, 1);
        let second = cache.resolve(job, blob, UNIT, 4096);
        let whole = cache.resolve(job, blob, 0, 2 * UNIT).unwrap();
        assert!(
            read(&whole.file, 0, 2 * UNIT) == data,
            "a unit reads as a hole"
        );
        assert_eq!(
            read(&second.unwrap().file, UNIT, UNIT),
            data[UNIT as usize..]
        );
    }

    #[test]
    fn a_file_replaced_under_a_resolve_is_resolved_again_a_bounded_number_of_times() {
        let dir = TempDir::new("replaced");
        let (cache, blob, data) = cache_with_blob(&dir, 1);
        let job = JobId::new(1, 2);
        drop(cache.resolve(job, blob, 0, 4096).unwrap());

        quarantine_at(&cache, blob, Step::Opened, 1);
        let resolved = cache.resolve(job, blob, 0, 4096).unwrap();
        assert_eq!(read(&resolved.file, 0, UNIT), data);
        let path = cache.blob_file_path(&blob).unwrap();
        assert_eq!(
            resolved.file.metadata().unwrap().ino(),
            fs::metadata(path).unwrap().ino()
        );

        // Replaced every time it is opened, the file is given up on rather than chased for ever.
        quarantine_at(&cache, blob, Step::Opened, usize::MAX);
        assert!(cache.resolve(job, blob, 0, 4096).is_err());
    }

    #[test]
    fn a_file_replaced_after_its_units_were_seen_present_is_filled_again() {
        let dir = TempDir::new("replaced-present");
        let (cache, blob, data) = cache_with_blob(&dir, 2);
        let cache = Arc::new(cache);
        let (job, other) = (JobId::new(1, 6), JobId::new(1, 7));

        // Once this resolve has seen unit 1 present, the file is quarantined and another job's
        // resolve makes a new one that holds unit 0 only.
        let (inner, mut once) = (Arc::clone(&cache), true);
        on_step(&cache, move |step| {
            if step == Step::Present && std::mem::take(&mut once) {
                quarantine(&inner.state, &inner.manifests_dir, &blob);
                drop(inner.resolve(other, blob, 0, 4096).unwrap());
            }
        });
        let resolved = cache.resolve(job, blob, UNIT, 4096).unwrap();
        *cache.step_hook.lock().unwrap() = None;
        assert_eq!(
            (resolved.present_offset, resolved.present_len),
            (UNIT, UNIT)
        );
        let mut unit = vec![0; UNIT as usize];
        resolved.file.read_exact_at(&mut unit, UNIT).unwrap();
        assert!(unit == data[UNIT as usize..], "a unit reads as a hole");
    }

    #[test]
    fn detach_leased_file_with_none_does_not_evict_committed_entry() {
        let dir = TempDir::new("detach-none");
        let (cache, blob, _) = cache_with_blob(&dir, 1);
        let job = JobId::new(1, 3);
        let first = cache.resolve(job, blob, 0, 4096).unwrap();
        let ino = first.file.metadata().unwrap().ino();

        // A stale caller that observed `expected_gen = None` must not evict or unlink a
        // newly committed entry.
        cache.detach_leased_file(&blob, None);
        assert!(cache.contains_blob(&blob));
        let path = cache.blob_file_path(&blob).unwrap();
        assert_eq!(fs::metadata(path).unwrap().ino(), ino);
        let second = cache.resolve(job, blob, 0, 4096).unwrap();
        assert_eq!(second.file.metadata().unwrap().ino(), ino);
    }

    #[test]
    fn an_empty_request_at_the_end_of_a_blob_resolves_its_last_unit() {
        let dir = TempDir::new("empty-at-end");
        let (cache, blob, data) = cache_with_blob(&dir, 2);
        let job = JobId::new(1, 8);
        // Cold, then warm.
        for _ in 0..2 {
            let resolved = cache.resolve(job, blob, 2 * UNIT, 0).unwrap();
            assert_eq!(
                (
                    resolved.present_offset,
                    resolved.present_len,
                    resolved.total_len
                ),
                (UNIT, UNIT, 2 * UNIT)
            );
            assert_eq!(read(&resolved.file, UNIT, UNIT), data[UNIT as usize..]);
        }
        assert!(matches!(
            cache.resolve(job, blob, 2 * UNIT + 1, 0),
            Err(PagerError::OutOfBounds { .. })
        ));

        // The presence question names the same unit: there with unit 1, not there without it.
        let present = cache
            .query_present(job, blob, 2 * UNIT, 0)
            .unwrap()
            .unwrap();
        assert_eq!((present.present_offset, present.present_len), (UNIT, UNIT));
        let other_dir = TempDir::new("empty-at-end-unit-0");
        let (other, blob, _) = cache_with_blob(&other_dir, 2);
        drop(other.resolve(job, blob, 0, 4096).unwrap());
        assert!(
            other
                .query_present(job, blob, 2 * UNIT, 0)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn mid_resolve_quarantine_charges_job_once() {
        let dir = TempDir::new("quarantine-charge");
        let (cache, blob, _) = cache_with_blob(&dir, 2);
        let seeder = JobId::new(1, 4);
        let victim = JobId::new(1, 5);
        drop(cache.resolve(seeder, blob, 0, 4096).unwrap());

        // Quarantine happens mid-`resolve_slow` after writing unit 1, forcing a retry onto a
        // fresh inode. Subsequent resolves of the same blob by `victim` must charge once total.
        quarantine_at(&cache, blob, Step::Written, 1);
        let first = cache.resolve(victim, blob, UNIT, 4096).unwrap();
        let second = cache.resolve(victim, blob, 0, 4096).unwrap();
        assert_eq!(
            first.file.metadata().unwrap().ino(),
            second.file.metadata().unwrap().ino()
        );
        assert_eq!(
            cache.job_charged_bytes(victim),
            file_charge(2 * UNIT, UNIT),
            "mid-resolve detach/quarantine must not double-charge on subsequent resolves"
        );
    }

    #[test]
    fn unlinked_fd_retains_tenant_charge_across_detach_until_release_job() {
        let dir = TempDir::new("tenant-unlinked-fd");
        let data: Vec<u8> = (0..4 * UNIT).map(|i| (i * 13 + 5) as u8).collect();
        let (blob, manifest) =
            LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
        let store = MemoryStore::new();
        store.put(&blob, &data).unwrap();
        store.put_leaf_manifest(&blob, &manifest).unwrap();

        let mut cfg = CacheConfig::new(dir.0.join("cache"));
        cfg.boot_id_override = Some("boot".into());
        cfg.max_tenant_bytes = Some(8 * UNIT);
        let cache = PagerCache::open(cfg, Arc::new(store)).unwrap();

        let tenant_a = 42u64;
        let job1 = JobId::new(1, 10);
        let job2 = JobId::new(1, 11);
        cache.register_job_tenant(job1, tenant_a);
        cache.register_job_tenant(job2, tenant_a);

        let r1 = cache.resolve(job1, blob, 0, UNIT).unwrap();
        let old_ino = r1.file.metadata().unwrap().ino();
        let old_gen = cache.state.lock().unwrap().entries[&blob].generation;
        assert_eq!(cache.tenant_bytes(tenant_a), 4 * UNIT);

        // Detach the live file while job1 still holds its open unlinked FD `r1.file`.
        cache.detach_leased_file(&blob, Some(old_gen));
        assert!(!cache.contains_blob(&blob));
        assert_eq!(
            cache.tenant_bytes(tenant_a),
            4 * UNIT,
            "tenant charge for unlinked generation must remain until job1 releases"
        );
        assert_eq!(read(&r1.file, 0, UNIT), data[..UNIT as usize]);

        // Job 2 fetches a fresh generation of the same BlobId: tenant A is charged for both.
        let r2 = cache.resolve(job2, blob, 0, UNIT).unwrap();
        assert_ne!(r2.file.metadata().unwrap().ino(), old_ino);
        assert_eq!(cache.tenant_bytes(tenant_a), 8 * UNIT);

        // Releasing job1 refunds only old_gen; new_gen stays charged for job2.
        drop(r1);
        cache.release_job(job1);
        assert_eq!(cache.tenant_bytes(tenant_a), 4 * UNIT);

        drop(r2);
        cache.release_job(job2);
        assert_eq!(cache.tenant_bytes(tenant_a), 0);
        assert_eq!(cache.active_tenants(), 0);
    }

    fn whole_get_store(dir: &TempDir) -> (Arc<LocalDirStore>, CacheConfig) {
        let store = LocalDirStore::open(dir.0.join("store")).unwrap();
        let mut config = CacheConfig::new(dir.0.join("cache"));
        config.fetch_unit_bytes = UNIT as usize;
        config.max_job_bytes = Some(u64::MAX);
        (Arc::new(store), config)
    }

    fn put_raw(store: &LocalDirStore, units: u64, byte: u8) -> BlobId {
        let data = vec![byte; (units * UNIT) as usize];
        let (id, _) = LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
        store.put(&id, &data).unwrap();
        id
    }

    #[test]
    fn published_metadata_shares_whole_get_until_resolves_return() {
        let dir = TempDir::new("whole-lifetime");
        let (store, config) = whole_get_store(&dir);
        let id = put_raw(&store, 3, 19);
        let cache = Arc::new(PagerCache::open(config, store).unwrap());
        let job = JobId::new(2, 1);
        let inner = Arc::downgrade(&cache);
        on_step(&cache, move |step| {
            if step == Step::Present {
                let cache = inner.upgrade().unwrap();
                let second = cache.resolve(job, id, UNIT, 4).unwrap();
                assert_eq!(read(&second.file, UNIT, 4), [19; 4]);
                assert_eq!(cache.stats().upstream_fetches, 0);
            }
        });
        let first = cache.resolve(job, id, 0, 4).unwrap();
        *cache.step_hook.lock().unwrap() = None;
        assert_eq!(read(&first.file, 0, 4), [19; 4]);
        assert!(cache.is_unit_present(&id, 1));

        let last = cache.resolve(job, id, 2 * UNIT, 4).unwrap();
        assert_eq!(read(&last.file, 2 * UNIT, 4), [19; 4]);
        assert_eq!(cache.stats().upstream_fetches, 1);
        assert_eq!(cache.stats().upstream_bytes_fetched, UNIT);
    }

    #[test]
    fn partial_whole_get_prefetch_leaves_other_units_unchargeable() {
        for limit in [UNIT, file_charge(UNIT, UNIT), file_charge(3 * UNIT, UNIT)] {
            let dir = TempDir::new("whole-query");
            let (store, mut config) = whole_get_store(&dir);
            config.max_job_bytes = Some(limit);
            let id = put_raw(&store, 3, 19);
            let other = put_raw(&store, 1, 23);
            let cache = PagerCache::open(config, store).unwrap();
            let job = JobId::new(2, 1);
            cache.register_job_tenant(job, 9);
            cache.prefetch_range(id, UNIT, 4096).unwrap();
            assert!(cache.query_present(job, id, 0, 4096).unwrap().is_none());
            assert_eq!(cache.job_charged_bytes(job), 0);
            assert_eq!(cache.tenant_bytes(9), 0);
            if limit >= file_charge(UNIT, UNIT) {
                let result = cache.resolve(job, other, 0, 4096).unwrap();
                assert_eq!(read(&result.file, 0, 4096), vec![23; 4096]);
                assert_eq!(cache.job_charged_bytes(job), file_charge(UNIT, UNIT));
            }
        }
    }

    #[test]
    fn partial_whole_get_leaves_room_for_another_jobs_reopen() {
        let dir = TempDir::new("whole-reopen");
        let (store, mut config) = whole_get_store(&dir);
        config.max_cache_bytes = 3 * UNIT;
        config.max_job_bytes = Some(794_624);
        let id = put_raw(&store, 3, 19);
        let data = vec![23; (2 * UNIT) as usize];
        let (other, manifest) =
            LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
        store.put(&other, &data).unwrap();
        store.put_leaf_manifest_sidecar(&other, &manifest).unwrap();
        let cache = PagerCache::open(config, store).unwrap();
        let (a, b) = (JobId::new(2, 1), JobId::new(2, 2));
        let held = cache.resolve(a, id, 0, 4096).unwrap();
        drop(cache.resolve(b, other, 0, 4096).unwrap());
        cache.unpin_blob(b, other);
        let reopened = cache.resolve(b, other, 0, 4096).unwrap();
        assert_eq!(cache.stats().evictions, 0);
        assert_eq!(cache.job_charged_bytes(b), 532_480);
        assert_eq!(read(&reopened.file, 0, 4096), data[..4096]);
        assert_eq!(read(&held.file, 0, 4096), vec![19; 4096]);
    }

    #[test]
    fn partial_whole_get_accounts_and_records_one_unit() {
        let dir = TempDir::new("whole-one-record");
        let (store, mut config) = whole_get_store(&dir);
        config.max_cache_bytes = 3 * UNIT;
        let id = put_raw(&store, 3, 19);
        let cache = PagerCache::open(config, store).unwrap();
        let result = cache.resolve(JobId::new(2, 1), id, 0, 4096).unwrap();
        assert_eq!(read(&result.file, 0, 4096), vec![19; 4096]);
        assert_eq!(cache.stats().accounted_bytes, 262_144);
        let bytes = fs::read(cache.presence_file_path(&id).unwrap()).unwrap();
        let record = PresenceRecord::decode(&bytes).unwrap();
        assert_eq!(record.unit_count, 3);
        assert_eq!(record.present_unit_count(), 1);
        assert!(record.is_present(0));
    }

    #[test]
    fn whole_get_prefetched_unit_fits_the_job_limit() {
        let dir = TempDir::new("whole-prefetch");
        let (store, mut config) = whole_get_store(&dir);
        let id = put_raw(&store, 3, 19);
        config.accounting_mode = CacheAccountingMode::PresentUnits;
        config.max_job_bytes = Some(UNIT);
        let cache = PagerCache::open(config, store).unwrap();
        let job = JobId::new(2, 1);
        cache.prefetch_range(id, UNIT + 7, 4).unwrap();
        assert_eq!(cache.job_charged_bytes(job), 0);
        let result = cache.resolve(job, id, UNIT + 7, 4).unwrap();
        assert_eq!(read(&result.file, UNIT + 7, 4), [19; 4]);
        assert_eq!(cache.job_charged_bytes(job), UNIT);
        assert!(!cache.is_unit_present(&id, 0));
        assert!(!cache.is_unit_present(&id, 2));
        assert_eq!(cache.stats().upstream_fetches, 0);
    }

    #[test]
    fn whole_get_fits_beside_a_late_charge_to_the_same_job() {
        let dir = TempDir::new("whole-late-job");
        let (store, mut config) = whole_get_store(&dir);
        let id = put_raw(&store, 3, 19);
        let other = put_raw(&store, 2, 23);
        config.accounting_mode = CacheAccountingMode::PresentUnits;
        config.max_job_bytes = Some(3 * UNIT);
        let cache = Arc::new(PagerCache::open(config, store).unwrap());
        let job = JobId::new(2, 1);
        let inner = Arc::downgrade(&cache);
        on_step(&cache, move |step| {
            if step == Step::Present {
                let cache = inner.upgrade().unwrap();
                drop(cache.resolve(job, other, 0, 2 * UNIT).unwrap());
                assert_eq!(cache.job_charged_bytes(job), 2 * UNIT);
            }
        });
        let result = cache.resolve(job, id, UNIT, 4).unwrap();
        assert_eq!(read(&result.file, UNIT, 4), [19; 4]);
        assert_eq!(cache.job_charged_bytes(job), 3 * UNIT);
        assert!(cache.is_pinned(&id) && cache.is_pinned(&other));
    }

    #[test]
    fn whole_get_evicts_between_requested_unit_writes() {
        let dir = TempDir::new("whole-unit-eviction");
        let (store, mut config) = whole_get_store(&dir);
        let id = put_raw(&store, 3, 19);
        let victim = put_raw(&store, 2, 23);
        config.max_cache_bytes = 2 * UNIT;
        let cache = PagerCache::open(config, store).unwrap();
        cache.prefetch_range(victim, 0, 2 * UNIT).unwrap();
        let victim_path = cache.blob_file_path(&victim).unwrap();
        let writes = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&writes);
        on_step(&cache, move |step| {
            if step == Step::Written {
                seen.lock().unwrap().push(victim_path.exists());
            }
        });
        let result = cache.resolve(JobId::new(2, 1), id, UNIT, 2 * UNIT).unwrap();
        assert_eq!(*writes.lock().unwrap(), [true, false]);
        assert!(read(&result.file, UNIT, 2 * UNIT) == vec![19; (2 * UNIT) as usize]);
        assert!(!cache.is_unit_present(&id, 0));
        assert_eq!(cache.stats().evictions, 1);
        assert_eq!(cache.stats().upstream_fetches, 0);
    }

    #[test]
    fn whole_get_reuses_a_held_inode_without_a_presence_record() {
        let dir = TempDir::new("whole-held");
        let (store, config) = whole_get_store(&dir);
        let id = put_raw(&store, 3, 19);
        let cache = PagerCache::open(config.clone(), store.clone()).unwrap();
        let path = cache.blob_file_path(&id).unwrap();
        let held = File::create_new(&path).unwrap();
        held.try_lock_shared().unwrap();
        drop(cache);
        let cache = PagerCache::open(config, store).unwrap();
        assert!(!cache.presence_file_path(&id).unwrap().exists());
        let result = cache.resolve(JobId::new(2, 1), id, UNIT, 4).unwrap();
        let ino = held.metadata().unwrap().ino();
        assert_eq!(result.file.metadata().unwrap().ino(), ino);
        assert_eq!(fs::metadata(&path).unwrap().ino(), ino);
        assert_eq!(read(&held, UNIT, 4), [19; 4]);
        assert_eq!(read(&held, 0, 4), [0; 4]);
        assert_eq!(read(&held, 2 * UNIT, 4), [0; 4]);
        assert!(!cache.is_unit_present(&id, 0));
        assert!(!cache.is_unit_present(&id, 2));
    }

    #[test]
    fn whole_get_keeps_an_unpinned_victim_when_only_one_unit_fits() {
        let dir = TempDir::new("whole-free-room");
        let (store, mut config) = whole_get_store(&dir);
        let id = put_raw(&store, 3, 19);
        let victim = put_raw(&store, 2, 23);
        config.max_cache_bytes = 3 * UNIT;
        let cache = PagerCache::open(config, store).unwrap();
        cache.prefetch_range(victim, 0, 2 * UNIT).unwrap();
        assert!(!cache.is_pinned(&victim));
        let result = cache.resolve(JobId::new(2, 1), id, UNIT, 4).unwrap();
        assert_eq!(read(&result.file, UNIT, 4), [19; 4]);
        assert_eq!(cache.stats().accounted_bytes, 3 * UNIT);
        assert_eq!(cache.stats().evictions, 0);
        assert!(cache.is_unit_present(&victim, 0) && cache.is_unit_present(&victim, 1));
        assert!(cache.blob_file_path(&victim).unwrap().exists());
        assert!(!cache.is_unit_present(&id, 0));
        assert!(!cache.is_unit_present(&id, 2));
    }

    #[test]
    fn a_replaced_whole_get_write_records_only_the_retry() {
        let dir = TempDir::new("whole-replaced");
        let store = LocalDirStore::open(dir.0.join("store")).unwrap();
        let data: Vec<_> = (0..3 * UNIT).map(|n| (n / 311 + n) as u8).collect();
        let (id, _) = LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
        store.put(&id, &data).unwrap();
        let mut config = CacheConfig::new(dir.0.join("cache"));
        config.fetch_unit_bytes = UNIT as usize;
        let cache = PagerCache::open(config, Arc::new(store)).unwrap();
        let path = cache.blob_file_path(&id).unwrap();
        let writes = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&writes);
        on_step(&cache, move |step| {
            if step == Step::Written && seen.fetch_add(1, Ordering::Relaxed) == 0 {
                fs::remove_file(&path).unwrap();
                File::create_new(&path).unwrap();
            }
        });
        let job = JobId::new(2, 1);
        let result = cache.resolve(job, id, 0, 3 * UNIT).unwrap();
        assert_eq!(writes.load(Ordering::Relaxed), 4);
        assert!(read(&result.file, 0, 3 * UNIT) == data);
        assert!((0..3).all(|u| cache.is_unit_present(&id, u)));
        assert_eq!(cache.stats().upstream_fetches, 0);
        assert_eq!(cache.job_charged_bytes(job), file_charge(3 * UNIT, UNIT));
    }

    #[test]
    fn quarantine_cannot_publish_a_stale_whole_blob_bitmap() {
        let dir = TempDir::new("whole-quarantine-record");
        let mut config = CacheConfig::new(&dir.0);
        config.fetch_unit_bytes = UNIT as usize;
        let cache = PagerCache::open(config, Arc::new(MemoryStore::new())).unwrap();
        let data = vec![17; (2 * UNIT as usize) + 19];
        let (id, _) = LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
        let file = cache.blob_file_path(&id).unwrap();
        let record = cache.presence_file_path(&id).unwrap();
        quarantine_at(&cache, id, Step::PresenceStaged, 1);
        cache
            .commit_unit(
                id,
                data.len() as u64,
                1,
                &data[UNIT as usize..2 * UNIT as usize],
                &file,
                &record,
            )
            .unwrap();
        assert!(!cache.contains_blob(&id));
        assert!(!file.exists());
        assert!(!record.exists());
        assert_eq!(cache.stats().accounted_bytes, 0);
    }

    fn default_cache_with_blob(dir: &TempDir, len: usize) -> (PagerCache, BlobId, Vec<u8>) {
        let data: Vec<u8> = (0..len).map(|i| (i * 31 + i / 1021) as u8).collect();
        let (blob, manifest) =
            LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
        let store = MemoryStore::new();
        store.put(&blob, &data).unwrap();
        store.put_leaf_manifest(&blob, &manifest).unwrap();
        let cfg = CacheConfig::new(dir.0.join("cache"));
        (PagerCache::open(cfg, Arc::new(store)).unwrap(), blob, data)
    }

    #[test]
    fn a_record_of_an_earlier_presence_version_is_not_recovered() {
        let dir = TempDir::new("old-presence");
        let data: Vec<u8> = (0..2 * UNIT).map(|i| (i * 13 + i / 509) as u8).collect();
        let (blob, manifest) =
            LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
        let store = MemoryStore::new();
        store.put(&blob, &data).unwrap();
        store.put_leaf_manifest(&blob, &manifest).unwrap();
        let store: Arc<dyn PagerBlobStore> = Arc::new(store);
        let open =
            || PagerCache::open(CacheConfig::new(dir.0.join("cache")), Arc::clone(&store)).unwrap();
        let job = JobId::new(1, 30);

        let cache = open();
        drop(cache.resolve(job, blob, 0, 4096).unwrap());
        let file = cache.blob_file_path(&blob).unwrap();
        let record = cache.presence_file_path(&blob).unwrap();
        drop(cache);
        // What a version 1 cache can have left: its record, and other bytes of the same length.
        let old = PresenceRecord::decode(&fs::read(&record).unwrap()).unwrap();
        fs::write(&record, old.encode_as(1)).unwrap();
        fs::remove_file(&file).unwrap();
        fs::write(&file, vec![0; data.len()]).unwrap();

        let cache = open();
        assert_eq!(cache.stats().recovered_blobs, 0);
        let again = cache.resolve(job, blob, 0, 4096).unwrap();
        assert!(read(&again.file, 0, 2 * UNIT) == data);
    }

    #[test]
    fn an_empty_blobs_file_that_outlived_its_record_is_emptied() {
        let dir = TempDir::new("held-empty");
        let (blob, manifest) =
            LeafManifest::compute(BlobClass::Data, &[], DEFAULT_LEAF_SIZE).unwrap();
        let store = MemoryStore::new();
        store.put(&blob, &[]).unwrap();
        store.put_leaf_manifest(&blob, &manifest).unwrap();
        let store: Arc<dyn PagerBlobStore> = Arc::new(store);
        let open =
            || PagerCache::open(CacheConfig::new(dir.0.join("cache")), Arc::clone(&store)).unwrap();
        let job = JobId::new(1, 31);

        let cache = open();
        drop(cache.resolve(job, blob, 0, 0).unwrap());
        let file = cache.blob_file_path(&blob).unwrap();
        let record = cache.presence_file_path(&blob).unwrap();
        drop(cache);
        // A version 1 record, and a file with other bytes that a sandbox still holds.
        let old = PresenceRecord::decode(&fs::read(&record).unwrap()).unwrap();
        fs::write(&record, old.encode_as(1)).unwrap();
        fs::remove_file(&file).unwrap();
        fs::write(&file, b"stale").unwrap();
        let held = File::open(&file).unwrap();
        held.try_lock_shared().unwrap();

        let cache = open();
        let again = cache.resolve(job, blob, 0, 0).unwrap();
        assert_eq!(again.total_len, 0);
        assert_eq!(again.file.metadata().unwrap().len(), 0);
        assert_eq!(held.metadata().unwrap().len(), 0);
    }

    #[test]
    fn by_default_a_blob_is_one_upstream_read_that_ends_at_its_length() {
        let dir = TempDir::new("default-fill");
        let len = 3 * UNIT + 4096;
        let (cache, blob, data) = default_cache_with_blob(&dir, len as usize);
        let job = JobId::new(1, 20);

        let inside = cache.resolve(job, blob, 2 * UNIT + 8192, 4096).unwrap();
        assert_eq!((inside.present_offset, inside.present_len), (0, len));
        assert!(read(&inside.file, 0, len) == data);
        let stats = cache.stats();
        assert_eq!(
            (stats.upstream_fetches, stats.upstream_bytes_fetched),
            (1, len)
        );

        drop(cache.resolve(job, blob, 0, 4096).unwrap());
        drop(cache.resolve(job, blob, len - 4096, 4096).unwrap());
        assert_eq!(cache.stats().upstream_fetches, 1);

        // The job pays for the file it holds, not for a fill unit.
        assert_eq!(
            cache.job_charged_bytes(job),
            file_charge(len, JOB_CHARGE_UNIT)
        );
        assert_eq!(cache.job_charged_bytes(job), 4 * UNIT + SIDECAR_CHARGE);
    }

    #[test]
    fn by_default_a_blob_past_the_fill_unit_is_read_in_units_counted_from_its_first_byte() {
        let dir = TempDir::new("default-fill-long");
        let unit = DEFAULT_FILL_UNIT as u64;
        let len = unit + UNIT;
        let (cache, blob, data) = default_cache_with_blob(&dir, len as usize);
        let job = JobId::new(1, 21);

        // A page past the first unit reads the short second unit and nothing before it.
        let tail = cache.resolve(job, blob, unit + 4096, 4096).unwrap();
        assert_eq!((tail.present_offset, tail.present_len), (unit, UNIT));
        assert!(read(&tail.file, unit, UNIT) == data[unit as usize..]);
        let stats = cache.stats();
        assert_eq!(
            (stats.upstream_fetches, stats.upstream_bytes_fetched),
            (1, UNIT)
        );

        // A page in the middle of the first unit reads that unit from byte zero.
        let head = cache.resolve(job, blob, unit / 2, 4096).unwrap();
        assert_eq!((head.present_offset, head.present_len), (0, unit));
        assert!(read(&head.file, 0, len) == data);
        let stats = cache.stats();
        assert_eq!(
            (stats.upstream_fetches, stats.upstream_bytes_fetched),
            (2, len)
        );
    }

    #[test]
    fn stale_presence_record_for_replaced_inode_is_discarded_on_restart() {
        let dir = TempDir::new("stale-presence-inode");
        let data: Vec<u8> = (0..2 * UNIT)
            .map(|i| ((i * 17 + i / 503) % 251 + 1) as u8)
            .collect();
        let (blob, manifest) =
            LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
        let store = MemoryStore::new();
        store.put(&blob, &data).unwrap();
        store.put_leaf_manifest(&blob, &manifest).unwrap();
        let store: Arc<dyn PagerBlobStore> = Arc::new(store);
        let open = || {
            let mut cfg = CacheConfig::new(dir.0.join("cache"));
            cfg.fetch_unit_bytes = UNIT as usize;
            cfg.boot_id_override = Some("boot".into());
            PagerCache::open(cfg, Arc::clone(&store)).unwrap()
        };
        let job = JobId::new(1, 40);

        let cache = open();
        let blob_path = cache.blob_file_path(&blob).unwrap();
        let presence_path = cache.presence_file_path(&blob).unwrap();

        // Resolve unit 0 and capture the persisted `.pres` bytes bound to the first inode.
        // Keep `first` open across replacement so the OS cannot recycle the unlinked inode.
        let first = cache.resolve(job, blob, 0, 4096).unwrap();
        let old_meta = first.file.metadata().unwrap();
        let (old_dev, old_ino) = (old_meta.dev(), old_meta.ino());
        let stale_pres_bytes = fs::read(&presence_path).unwrap();
        let stale_pres = PresenceRecord::decode(&stale_pres_bytes).unwrap();
        assert_eq!(
            (stale_pres.file_dev, stale_pres.file_ino),
            (old_dev, old_ino)
        );
        assert!(stale_pres.is_present(0));
        assert!(!stale_pres.is_present(1));

        // Quarantine the old file and resolve unit 1 into a replacement cache file (new inode)
        // whose unit 0 is a hole.
        quarantine(&cache.state, &cache.manifests_dir, &blob);
        let replacement = cache.resolve(job, blob, UNIT, 4096).unwrap();
        let new_meta = replacement.file.metadata().unwrap();
        let (new_dev, new_ino) = (new_meta.dev(), new_meta.ino());
        assert_ne!((new_dev, new_ino), (old_dev, old_ino));
        assert_eq!(read(&replacement.file, 0, 4096), vec![0u8; 4096]);
        assert_eq!(
            read(&replacement.file, UNIT, 4096),
            data[UNIT as usize..UNIT as usize + 4096]
        );

        // Overwrite the `.pres` path with the stale generation's record (naming the old inode and
        // claiming unit 0 is present), then restart the pager while `replacement` stays held.
        fs::write(&presence_path, &stale_pres_bytes).unwrap();
        drop(first);
        drop(cache);

        let cache = open();
        assert_eq!(cache.stats().recovered_blobs, 0);
        assert_eq!(cache.stats().recovered_units, 0);
        assert!(!presence_path.exists());
        assert!(blob_path.exists());

        // Resolving unit 0 must re-fetch from the backing store instead of reading zeros from the
        // hole in the replacement file.
        let reopened = cache.resolve(job, blob, 0, 4096).unwrap();
        assert!(read(&reopened.file, 0, UNIT) == data[..UNIT as usize]);
        assert_eq!(cache.stats().upstream_fetches, 1);
        let fresh_pres = PresenceRecord::decode(&fs::read(&presence_path).unwrap()).unwrap();
        assert_eq!(
            (fresh_pres.file_dev, fresh_pres.file_ino),
            (new_dev, new_ino)
        );
        drop(replacement);
    }

    #[test]
    fn quarantine_and_replace_at_presence_staged_survives_restart() {
        let dir = TempDir::new("presence-staged-replace-restart");
        let data: Vec<u8> = (0..2 * UNIT)
            .map(|i| ((i * 23 + i / 499) % 251 + 1) as u8)
            .collect();
        let (blob, manifest) =
            LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
        let store = MemoryStore::new();
        store.put(&blob, &data).unwrap();
        store.put_leaf_manifest(&blob, &manifest).unwrap();
        let store: Arc<dyn PagerBlobStore> = Arc::new(store);
        let open = || {
            let mut cfg = CacheConfig::new(dir.0.join("cache"));
            cfg.fetch_unit_bytes = UNIT as usize;
            cfg.boot_id_override = Some("boot".into());
            PagerCache::open(cfg, Arc::clone(&store)).unwrap()
        };
        let job = JobId::new(1, 41);

        let cache = Arc::new(open());
        let blob_path = cache.blob_file_path(&blob).unwrap();
        let presence_path = cache.presence_file_path(&blob).unwrap();

        let inner = Arc::downgrade(&cache);
        let (state, manifests) = (Arc::clone(&cache.state), cache.manifests_dir.clone());
        let fired = Arc::new(AtomicBool::new(false));
        let fired_hook = Arc::clone(&fired);
        on_step(&cache, move |step| {
            if step == Step::PresenceStaged && !fired_hook.swap(true, Ordering::SeqCst) {
                quarantine(&state, &manifests, &blob);
                let cache = inner.upgrade().unwrap();
                drop(cache.resolve(job, blob, UNIT, 4096).unwrap());
            }
        });

        // Commit unit 0 on the first generation; at `Step::PresenceStaged`, the hook quarantines
        // it and resolves unit 1 into a replacement generation (leaving unit 0 as a hole).
        cache
            .commit_unit(
                blob,
                data.len() as u64,
                0,
                &data[..UNIT as usize],
                &blob_path,
                &presence_path,
            )
            .unwrap();
        assert!(fired.load(Ordering::SeqCst));

        // Restart the pager from disk: the replacement's presence record must name only unit 1
        // and bind to the replacement file's `(dev, ino)`.
        drop(cache);
        let cache = open();
        assert_eq!(cache.stats().recovered_blobs, 1);
        assert_eq!(cache.stats().recovered_units, 1);
        assert!(!cache.is_unit_present(&blob, 0));
        assert!(cache.is_unit_present(&blob, 1));

        let reopened = cache.resolve(job, blob, 0, 4096).unwrap();
        assert!(read(&reopened.file, 0, UNIT) == data[..UNIT as usize]);
        assert_eq!(cache.stats().upstream_fetches, 1);
    }
}
