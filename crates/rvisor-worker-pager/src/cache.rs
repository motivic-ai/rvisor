//! Sparse host blob cache, trustless range verification, in-flight fetch deduplication,
//! pin-aware LRU eviction, and restart recovery.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

#[cfg(not(unix))]
use std::io::{Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::FileExt;

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, Codec, DEFAULT_FETCH_UNIT,
    DEFAULT_LEAF_SIZE, FRAMED_MAGIC, FramedHeader, LeafManifest, LocalDirStore, MIN_LEAF_SIZE,
    MemoryStore, S3Store, TieredStore, decode_framed_header, decode_framed_leaf, hex_encode,
};
use rvisor_protocol::JobId;

use crate::error::{ErrorCode, PagerError};
use crate::presence::{
    PresenceRecord, check_or_reset_boot_marker, cleanup_tmp_files, format_blob_filename,
    parse_blob_filename, write_file_atomic,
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
    /// Each distinct cache file a job pins or is handed a descriptor for costs [`file_charge`] of
    /// its blob's full length, however little of it is read. A descriptor keeps its whole file on
    /// disk whatever the budget says, and the pager cannot see one being closed (the `flock` is
    /// advisory), so nothing is refunded until [`PagerCache::release_job`]. A blob larger than
    /// the bound, or a job whose distinct blobs over its life (a file evicted and fetched again
    /// counts again) add up to more, is refused: size the bound, or the budget, for the largest
    /// guest the worker places. Jobs sharing a blob are each charged all of it.
    pub max_job_bytes: Option<u64>,
    /// Fetch-unit granularity in bytes (default [`DEFAULT_FETCH_UNIT`] = 256 KiB).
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

/// What one cache file of a `total_len` blob costs a job against [`CacheConfig::max_job_bytes`]:
/// its length rounded up to whole fetch units, at least one, plus [`SIDECAR_CHARGE`], so tiny
/// blobs cannot pin files, inodes and map entries for free.
pub fn file_charge(total_len: u64, fetch_unit_bytes: u64) -> u64 {
    total_len
        .div_ceil(fetch_unit_bytes)
        .max(1)
        .saturating_mul(fetch_unit_bytes)
        .saturating_add(SIDECAR_CHARGE)
}

impl CacheConfig {
    /// The effective [`CacheConfig::max_job_bytes`].
    pub fn job_limit(&self) -> u64 {
        self.max_job_bytes.unwrap_or(self.max_cache_bytes)
    }

    /// Create a default [`CacheConfig`] under `cache_dir` (256 MiB budget, 256 KiB fetch units,
    /// [`VerifyMode::Eager`]).
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            cache_dir: cache_dir.into(),
            max_cache_bytes: 256 * 1024 * 1024,
            max_job_bytes: None,
            fetch_unit_bytes: DEFAULT_FETCH_UNIT,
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
    /// Resolves refused because they would take a job past `max_job_bytes`.
    pub quota_denials: u64,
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

/// What one job has been handed: `bytes` only grows, and `blobs` are the ones whose current cache
/// file is already paid for.
#[derive(Default)]
struct JobCharge {
    blobs: HashSet<BlobId>,
    bytes: u64,
}

struct CacheState {
    entries: HashMap<BlobId, CachedBlobEntry>,
    metadata: HashMap<BlobId, BlobMetadata>,
    pins: HashMap<BlobId, HashSet<JobId>>,
    job_pins: HashMap<JobId, HashSet<BlobId>>,
    charges: HashMap<JobId, JobCharge>,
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
            active_fetches: HashMap::new(),
            held: HashSet::new(),
            unlocked: HashMap::new(),
            accounted_bytes: 0,
            lru_clock: 0,
            evictions: 0,
            evicted_bytes: 0,
        }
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

    /// A pin is charged like a resolve, so only cached blobs that fit under `limit` are pinned:
    /// one that is not cached has nothing to protect, and pinning it would make it free later.
    fn redeclare_pins(&mut self, job_id: JobId, new_blobs: &[BlobId], unit: u64, limit: u64) {
        self.release_all_pins(job_id);
        for &blob_id in new_blobs {
            let Some(entry) = self.entries.get_mut(&blob_id) else {
                continue;
            };
            entry.last_access = self.lru_clock.wrapping_add(1);
            self.lru_clock = entry.last_access;
            let cost = file_charge(entry.presence.total_len, unit);
            if self.charge(job_id, blob_id, cost, limit) {
                self.pin_blob(job_id, blob_id);
            }
        }
    }

    /// Charge `cost` for `blob_id`'s cache file to `job_id` unless it already is, refusing
    /// (`false`) when that would take the job past `limit`.
    fn charge(&mut self, job_id: JobId, blob_id: BlobId, cost: u64, limit: u64) -> bool {
        let charge = self.charges.entry(job_id).or_default();
        if charge.blobs.contains(&blob_id) {
            return true;
        }
        let Some(bytes) = charge.bytes.checked_add(cost).filter(|b| *b <= limit) else {
            return false;
        };
        charge.bytes = bytes;
        charge.blobs.insert(blob_id)
    }

    /// Whether [`Self::charge`] could take `cost` for `blob_id`, without taking it.
    fn fits(&self, job_id: JobId, blob_id: &BlobId, cost: u64, limit: u64) -> bool {
        self.charges.get(&job_id).map_or(cost <= limit, |c| {
            c.blobs.contains(blob_id) || c.bytes.checked_add(cost).is_some_and(|b| b <= limit)
        })
    }

    /// `blob_id`'s cache file is gone: whoever was handed it may still hold it, so they stay
    /// charged and pay again for its successor.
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

            // Quarantine the corrupted blob from the cache and gather affected pinning jobs.
            let (affected_jobs, paths_to_remove) = {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                let jobs: Vec<JobId> = guard
                    .pins
                    .get(&task.blob_id)
                    .map(|set| set.iter().copied().collect())
                    .unwrap_or_default();
                let mut paths = Vec::new();
                if let Some(entry) = guard.entries.remove(&task.blob_id) {
                    guard.accounted_bytes =
                        guard.accounted_bytes.saturating_sub(entry.committed_bytes);
                    guard.file_gone(&task.blob_id);
                    paths.push(entry.path);
                    paths.push(entry.presence_path);
                }
                if let Ok(stem) = format_blob_filename(&task.blob_id) {
                    paths.push(manifests_dir.join(format!("{stem}.lm")));
                }
                guard.metadata.remove(&task.blob_id);
                (jobs, paths)
            };
            for p in paths_to_remove {
                let _ = fs::remove_file(p);
            }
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

type InflightMetaMap = Mutex<HashMap<BlobId, Arc<InflightOp<BlobMetadata>>>>;
type InflightUnitMap = Mutex<HashMap<(BlobId, u32), Arc<InflightOp<()>>>>;

struct FastHitInfo {
    total_len: u64,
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
        };
        cache.evict_to_budget();
        Ok(cache)
    }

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

    /// Prefetch `[offset, offset + len)` of `blob_id` into the cache without permanently pinning
    /// the blob to any sandbox.
    pub fn prefetch_range(&self, blob_id: BlobId, offset: u64, len: u64) -> Result<(), PagerError> {
        let _ = self.resolve_internal(None, blob_id, offset, len)?;
        Ok(())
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

        // Fast path: blob is already present in cache and all requested units are committed!
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = check_fast_hit(&guard, &blob_id, offset, len, unit_bytes)?
                && hit.all_present
            {
                if let Some(job_id) = pin_for {
                    self.charge_job(&mut guard, job_id, blob_id, hit.total_len)?;
                    guard.pin_blob(job_id, blob_id);
                }
                let tick = guard.next_tick();
                if let Some(entry) = guard.entries.get_mut(&blob_id) {
                    entry.last_access = tick;
                }
                drop(guard);
                // Opened outside the lock; the same generation afterwards proves the descriptor
                // is the file just charged, and a replaced one is resolved again.
                let opened = open_shared(&hit.path);
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if guard.entries.get(&blob_id).map(|e| e.generation) != Some(hit.generation) {
                    drop(guard);
                    return self.resolve_internal(pin_for, blob_id, offset, len);
                }
                let (file, locked) = opened?;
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
            // A job that cannot afford even the smallest file is refused before any upstream
            // metadata fetch.
            if let Some(job_id) = pin_for {
                let cost = file_charge(0, unit_bytes);
                if !guard.fits(job_id, &blob_id, cost, self.config.job_limit()) {
                    return Err(self.quota_exceeded(&guard, job_id, cost));
                }
            }
        }

        self.resolve_slow(pin_for, blob_id, offset, len)
            .inspect_err(|_| self.forget_uncached(&blob_id))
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
        let meta = self.ensure_metadata(blob_id)?;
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
        let already_pinned = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(job) = pin_for {
                self.charge_job(&mut guard, job, blob_id, total_len)?;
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
            self.ensure_empty_blob_entry(&blob_id, &blob_path, &presence_path)?;
            let file = self.open_for(pin_for, blob_id, &blob_path)?;
            fetch_hold.commit();
            return Ok(ResolvedBlobRange {
                file,
                present_offset: 0,
                present_len: 0,
                total_len: 0,
            });
        }

        let (first_unit, last_unit) = unit_range.expect("non-empty blob has unit range");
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
            self.fetch_and_commit_unit(blob_id, &meta, unit_idx, &blob_path, &presence_path)?;
        }

        // Touch LRU and commit pin.
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let tick = guard.next_tick();
            if let Some(entry) = guard.entries.get_mut(&blob_id) {
                entry.last_access = tick;
            }
        }
        // Opened while the fetch hold still keeps eviction off this file, the one just charged.
        let file = self.open_for(pin_for, blob_id, &blob_path)?;
        fetch_hold.commit();
        let (present_offset, present_len) = compute_present_span(unit_range, unit_bytes, total_len);
        Ok(ResolvedBlobRange {
            file,
            present_offset,
            present_len,
            total_len,
        })
    }

    /// [`open_shared`] for a resolver whose fetch hold keeps eviction off the file.
    fn open_for(
        &self,
        pin_for: Option<JobId>,
        blob_id: BlobId,
        path: &Path,
    ) -> std::io::Result<File> {
        let (file, locked) = open_shared(path)?;
        if !locked {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.note_unlocked(pin_for, blob_id);
        }
        Ok(file)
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

    /// Forget `job_id`: release its pins and its `max_job_bytes` charge. For when the job is gone
    /// and its descriptors with it; a ring session ending proves neither, so that only releases
    /// the pins.
    pub fn release_job(&self, job_id: JobId) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.release_all_pins(job_id);
        guard.charges.remove(&job_id);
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

    fn charge_job(
        &self,
        state: &mut CacheState,
        job_id: JobId,
        blob_id: BlobId,
        total_len: u64,
    ) -> Result<(), PagerError> {
        let cost = file_charge(total_len, self.config.fetch_unit_bytes as u64);
        if state.charge(job_id, blob_id, cost, self.config.job_limit()) {
            return Ok(());
        }
        Err(self.quota_exceeded(state, job_id, cost))
    }

    fn quota_exceeded(&self, state: &CacheState, job_id: JobId, cost: u64) -> PagerError {
        self.quota_denials.fetch_add(1, Ordering::Relaxed);
        let charged = state.charges.get(&job_id).map_or(0, |c| c.bytes);
        PagerError::QuotaExceeded(format!(
            "job {job_id:?} was charged {charged} of {} bytes for its life and asked for {cost} more",
            self.config.job_limit()
        ))
    }

    /// Replace `job_id`'s pin set with those of `blobs` that are cached and fit under its
    /// `max_job_bytes` (called after a pager daemon restart).
    pub fn redeclare_pins(&self, job_id: JobId, blobs: &[BlobId]) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.redeclare_pins(
            job_id,
            blobs,
            self.config.fetch_unit_bytes as u64,
            self.config.job_limit(),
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
            metadata_entries: guard.metadata.len(),
            recovered_blobs: self.recovered_blobs,
            recovered_units: self.recovered_units,
            boot_cache_discarded: self.boot_cache_discarded,
        }
    }

    fn ensure_metadata(&self, blob_id: BlobId) -> Result<BlobMetadata, PagerError> {
        if let Some(meta) = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metadata
            .get(&blob_id)
            .cloned()
        {
            return Ok(meta);
        }

        // Deduplicate concurrent metadata/manifest loads for the same BlobId.
        let (op, is_leader) = {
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
            op: Arc<InflightOp<BlobMetadata>>,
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

        let result = self.load_metadata_from_disk_or_store(blob_id);
        match &result {
            Ok(meta) => {
                self.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .metadata
                    .insert(blob_id, meta.clone());
                cleanup.op.complete(Ok(meta.clone()));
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
                    && let Ok(header) = self.read_framed_header(&blob_id, prefix)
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
        //    If a raw blob merely starts with the ASCII bytes `b"RVFB"` without a valid RVFB
        //    header, fall through cleanly to Step 3 (raw verification).
        let head = self
            .store
            .head(&blob_id)?
            .ok_or_else(|| PagerError::NotFound(format!("blob {blob_id:?} not found")))?;
        if head.size >= 8 {
            let probe_len = head.size.min(8192) as usize;
            let prefix = self.store.get_range(&blob_id, 0, probe_len)?;
            if prefix.starts_with(&FRAMED_MAGIC)
                && let Ok(header) = self.read_framed_header(&blob_id, prefix)
            {
                if let Err(err) = header.manifest.verify_id(&blob_id) {
                    self.verify_failures.fetch_add(1, Ordering::Relaxed);
                    return Err(PagerError::VerificationFailed(err.to_string()));
                }
                let _ = write_file_atomic(&self.manifests_dir, &lm_path, &header.manifest.encode());
                return Ok(BlobMetadata {
                    total_len: header.manifest.raw_len,
                    manifest: Some(Arc::new(header.manifest.clone())),
                    layout: BackingLayout::Framed(Arc::new(header)),
                });
            }
        }

        // 3. Fallback: raw blob without sidecar — read full blob, derive & verify manifest.
        let raw = self.store.get(&blob_id)?;
        let (computed_id, manifest) =
            LeafManifest::compute(blob_id.tag.class(), &raw, DEFAULT_LEAF_SIZE)?;
        if computed_id != blob_id {
            self.verify_failures.fetch_add(1, Ordering::Relaxed);
            return Err(PagerError::VerificationFailed(format!(
                "blob id mismatch deriving manifest: expected {blob_id:?}, got {computed_id:?}"
            )));
        }
        let _ = write_file_atomic(&self.manifests_dir, &lm_path, &manifest.encode());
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
                let header = self.read_framed_header(blob_id, prefix)?;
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
        prefix: Vec<u8>,
    ) -> Result<FramedHeader, PagerError> {
        match decode_framed_header(&prefix) {
            Ok(h) => Ok(h),
            Err(BlobError::BufferTooShort { expected, .. }) => {
                let full_hdr = self.store.get_range(blob_id, 0, expected)?;
                Ok(decode_framed_header(&full_hdr)?)
            }
            Err(err) => Err(err.into()),
        }
    }

    fn ensure_empty_blob_entry(
        &self,
        blob_id: &BlobId,
        blob_path: &Path,
        presence_path: &Path,
    ) -> Result<(), PagerError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.entries.contains_key(blob_id) {
            return Ok(());
        }
        let _ = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(blob_path)?;
        let presence = PresenceRecord::new(*blob_id, self.config.fetch_unit_bytes as u32, 0)?;
        write_file_atomic(&self.presence_dir, presence_path, &presence.encode())?;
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
        Ok(())
    }

    fn fetch_and_commit_unit(
        &self,
        blob_id: BlobId,
        meta: &BlobMetadata,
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
            self.leader_fetch_and_commit_unit(blob_id, meta, unit_idx, blob_path, presence_path);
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
        meta: &BlobMetadata,
        unit_idx: u32,
        blob_path: &Path,
        presence_path: &Path,
    ) -> Result<(), PagerError> {
        // Double-check after becoming leader in case another fetch finished just before we inserted.
        if self.is_unit_present(&blob_id, unit_idx) {
            return Ok(());
        }

        let unit_size = self.config.fetch_unit_bytes as u64;
        let unit_offset = u64::from(unit_idx) * unit_size;
        let unit_end = unit_offset.saturating_add(unit_size).min(meta.total_len);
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

        // 2. Open/create the sparse host cache file (NEVER truncate existing file!) and pwrite.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(blob_path)?;
        if file.metadata()?.len() != meta.total_len {
            file.set_len(meta.total_len)?;
        }
        write_all_at_offset(&file, &unit_bytes, unit_offset)?;
        let physical = disk_bytes(&file.metadata()?);

        // 3. Update in-memory PresenceRecord, serialize atomic `.pres` write under per-blob lock,
        //    update byte accounting, and run pin-aware LRU eviction.
        let (persist_lock, encoded_pres, evicted) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let tick = guard.next_tick();
            if let std::collections::hash_map::Entry::Vacant(vacant) = guard.entries.entry(blob_id)
            {
                let presence = PresenceRecord::new(
                    blob_id,
                    self.config.fetch_unit_bytes as u32,
                    meta.total_len,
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

            let (persist_lock, encoded_pres) = {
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
                let pl = Arc::clone(&entry.persist_lock);
                let enc = entry.presence.encode();
                (pl, (enc, delta))
            };
            guard.accounted_bytes = guard.accounted_bytes.saturating_add(encoded_pres.1);
            let evicted = self.select_evictions_locked(&mut guard, false);
            (persist_lock, encoded_pres.0, evicted)
        };

        // Persist `.pres` atomically under per-blob lock so concurrent units of the same blob
        // always leave the union of committed bits on disk.
        {
            let _pl_guard = persist_lock.lock().unwrap_or_else(|e| e.into_inner());
            // Re-encode the latest in-memory bitmap snapshot while holding `persist_lock` so an
            // earlier unit cannot overwrite a newer unit's bit!
            let latest_bytes = {
                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .entries
                    .get(&blob_id)
                    .map(|e| e.presence.encode())
                    .unwrap_or(encoded_pres)
            };
            write_file_atomic(&self.presence_dir, presence_path, &latest_bytes)?;
        }

        drop(evicted);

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
        unit_range,
        all_present,
        path: entry.path.clone(),
        generation: entry.generation,
    }))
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
        if offset == total_len {
            return Ok(None);
        }
        let u = (offset / unit_bytes) as u32;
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

            // If fetch_unit_bytes changed across restart, keep the sparse file inode intact
            // (so any existing mapped fd stays valid) but reset presence to empty so every unit
            // is re-fetched and re-verified at the new granularity.
            let final_pres = if pres.fetch_unit_bytes == expected_fetch_unit {
                pres
            } else {
                let reset = PresenceRecord::new(expected_id, expected_fetch_unit, pres.total_len)?;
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

/// Open `path` and take an exclusive `flock` on it, which succeeds only if no descriptor handed
/// out by [`open_shared`] (in any process, including sandboxes that outlived a pager restart)
/// still holds a lock. A holder that drops or upgrades its own lock only changes what this says
/// about its own descriptor. Only a missing file counts as not in use: any other open or lock error
/// (EMFILE, ENOLCK, ...) proves nothing, so the blob stays.
fn lock_unheld(path: &Path) -> Result<Option<File>, InUse> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(InUse),
    };
    file.try_lock().map_err(|_| InUse)?;
    Ok(Some(file))
}

/// Open a blob file for a resolver and try a shared `flock` that lives as long as the descriptor
/// or any mapping of it, so eviction can tell the blob is still in use. It never waits: a job can
/// upgrade the descriptor it was given to the exclusive lock (no write access needed), and every
/// other job's resolve would then wait for ever. `false` means the descriptor is unlocked.
fn open_shared(path: &Path) -> std::io::Result<(File, bool)> {
    let file = File::open(path)?;
    let locked = file.try_lock_shared().is_ok();
    Ok((file, locked))
}

/// Take an exclusive `flock` on `<cache_dir>/.lock` for the cache's lifetime, so a second pager
/// on the same directory fails instead of deleting the first one's in-flight files in recovery.
fn lock_cache_dir(cache_dir: &Path) -> Result<File, PagerError> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(cache_dir.join(".lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(PagerError::InvalidConfig(format!(
            "cache dir {} is in use by another pager",
            cache_dir.display()
        ))),
        Err(std::fs::TryLockError::Error(e)) => Err(PagerError::Io(e)),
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
