//! Sparse host blob cache, trustless range verification, in-flight fetch deduplication,
//! pin-aware LRU eviction, and restart recovery.

use std::fmt;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, DEFAULT_FILL_UNIT, LeafManifest,
    LocalDirStore, MIN_LEAF_SIZE, MemoryStore, S3Store, TieredStore, hex_encode,
};
use rvisor_protocol::JobId;

use crate::error::PagerError;

mod inflight;
mod lifecycle;
mod resolve;
mod state;
#[cfg(test)]
mod tests;

pub use lifecycle::PagerCache;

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
