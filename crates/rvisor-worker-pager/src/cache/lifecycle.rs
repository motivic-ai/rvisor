use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
#[cfg(not(unix))]
use std::io::{Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobError, BlobId, DEFAULT_LEAF_SIZE, FRAMED_MAGIC, FramedHeader, LeafManifest,
    decode_framed_header,
};
use rvisor_protocol::{JobId, TenantId};

use crate::error::{ErrorCode, PagerError};
use crate::presence::{
    PresenceRecord, check_or_reset_boot_marker, cleanup_tmp_files, format_blob_filename,
    parse_blob_filename, write_file_atomic,
};

use super::inflight::{InflightOp, LazyVerifier};
use super::resolve::Step;
use super::state::{
    BackingLayout, BlobMetadata, BudgetDenial, CacheState, CachedBlobEntry, MAX_RESOLVE_RETRIES,
};
use super::{
    CacheAccountingMode, CacheConfig, CacheStats, JOB_CHARGE_UNIT, PagerBlobStore, VerifyMode,
};

#[cfg(test)]
pub(super) type StepHook = Box<dyn FnMut(Step) + Send>;

// Only resolvers sharing the cold metadata load own the GET buffer. The metadata cache
// keeps a weak reference so arrivals during the commit can also use it.
pub(super) type LoadedMetadata = (BlobMetadata, Option<Arc<Vec<u8>>>);
pub(super) type InflightMetaMap = Mutex<HashMap<BlobId, Arc<InflightOp<LoadedMetadata>>>>;
pub(super) type InflightUnitMap = Mutex<HashMap<(BlobId, u32), Arc<InflightOp<()>>>>;

/// Host sparse blob cache with trustless range verification, in-flight fetch deduplication,
/// pin-aware LRU eviction, and restart-surviving presence records.
pub struct PagerCache {
    pub(super) config: CacheConfig,
    pub(super) store: Arc<dyn PagerBlobStore>,
    pub(super) blobs_dir: PathBuf,
    pub(super) presence_dir: PathBuf,
    pub(super) manifests_dir: PathBuf,
    pub(super) state: Arc<Mutex<CacheState>>,
    pub(super) inflight_meta: InflightMetaMap,
    pub(super) inflight_units: InflightUnitMap,
    pub(super) lazy_verifier: Option<LazyVerifier>,
    pub(super) cache_hits: AtomicU64,
    pub(super) cache_misses: AtomicU64,
    pub(super) quota_denials: AtomicU64,
    pub(super) tenant_budget_rejections: AtomicU64,
    pub(super) inflight_coalesced: AtomicU64,
    pub(super) upstream_fetches: AtomicU64,
    pub(super) upstream_bytes_fetched: AtomicU64,
    pub(super) verify_failures: Arc<AtomicU64>,
    pub(super) lazy_verify_failures: Arc<AtomicU64>,
    pub(super) recovered_blobs: usize,
    pub(super) recovered_units: u64,
    pub(super) boot_cache_discarded: bool,
    pub(super) shutting_down: AtomicBool,
    pub(super) _dir_lock: File,
    #[cfg(test)]
    pub(super) step_hook: Mutex<Option<StepHook>>,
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
    pub(super) fn step(&self, step: Step) {
        let hook = self.step_hook.lock().unwrap().take();
        if let Some(mut hook) = hook {
            hook(step);
            self.step_hook.lock().unwrap().get_or_insert(hook);
        }
    }

    #[cfg(not(test))]
    pub(super) fn step(&self, _: Step) {}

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

    /// Detach a cached file whose open hit `WouldBlock` (another job holds a file lease on it),
    /// unlinking the path under the state lock (`unlink(2)` never waits for a lease) so existing
    /// holders keep their unlinked inode while subsequent resolves allocate a fresh file.
    pub(super) fn detach_leased_file(&self, blob_id: &BlobId, expected_gen: Option<u64>) {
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
    pub(super) fn forget_uncached(&self, blob_id: &BlobId) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.entries.contains_key(blob_id) || guard.is_fetching(blob_id) {
            return;
        }
        guard.metadata.remove(blob_id);
        if let Ok(lm_path) = self.manifest_file_path(blob_id) {
            let _ = fs::remove_file(lm_path);
        }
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

    pub(super) fn charge_job_and_tenant(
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

    pub(super) fn budget_denial_error(&self, job_id: JobId, denial: BudgetDenial) -> PagerError {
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

    pub(super) fn ensure_metadata(&self, blob_id: BlobId) -> Result<LoadedMetadata, PagerError> {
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
    pub(super) fn remove_orphan_blob_file(
        &self,
        blob_id: &BlobId,
        blob_path: &Path,
        dev: u64,
        ino: u64,
    ) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.entries.contains_key(blob_id)
            && fs::metadata(blob_path).is_ok_and(|m| m.dev() == dev && m.ino() == ino)
        {
            let _ = fs::remove_file(blob_path);
        }
    }

    pub(super) fn ensure_empty_blob_entry(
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
    pub(super) fn select_evictions_locked(
        &self,
        state: &mut CacheState,
        recheck_held: bool,
    ) -> Vec<File> {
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
pub(super) fn disk_bytes(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.blocks() * 512
}

/// A blob file some descriptor from [`open_shared`] still holds open or mapped, or one whose use
/// could not be ruled out.
pub(super) struct InUse;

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
pub(super) fn open_writable_nonblock(path: &Path, create: bool) -> std::io::Result<(File, bool)> {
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
pub(super) fn lock_unheld(path: &Path) -> Result<Option<File>, InUse> {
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
pub(super) fn open_shared(path: &Path) -> std::io::Result<(File, bool)> {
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
pub(super) fn write_all_at_offset(file: &File, data: &[u8], offset: u64) -> std::io::Result<()> {
    file.write_all_at(data, offset)
}

#[cfg(not(unix))]
pub(super) fn write_all_at_offset(
    mut file: &File,
    data: &[u8],
    offset: u64,
) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(data)
}
