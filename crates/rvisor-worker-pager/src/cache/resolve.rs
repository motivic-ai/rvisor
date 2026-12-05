use std::fs::{self, File};
use std::io::ErrorKind;
#[cfg(not(unix))]
use std::io::{Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use rvisor_blob::{BlobId, Codec, decode_framed_leaf};
use rvisor_protocol::JobId;

use crate::error::{ErrorCode, PagerError};
use crate::presence::{PresenceRecord, stage_file};

use super::inflight::{ActiveFetchGuard, InflightOp, LazyVerifyTask};
use super::lifecycle::{
    InflightUnitMap, LoadedMetadata, PagerCache, disk_bytes, open_shared, open_writable_nonblock,
    write_all_at_offset,
};
use super::state::{BackingLayout, CacheState, CachedBlobEntry, MAX_RESOLVE_RETRIES};
use super::{CacheAccountingMode, JOB_CHARGE_UNIT, ResolvedBlobRange, VerifyMode, file_charge};

/// Where a unit test can act in the middle of a resolve.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Step {
    /// A resolver opened a cache file and has not yet checked it is still the current one.
    Opened,
    /// A resolver saw every unit it needs present and has not yet opened the cache file.
    Present,
    /// A unit was written into a cache file and is not yet recorded.
    Written,
    /// The presence bitmap is ready to rename into place.
    PresenceStaged,
}

struct FastHitInfo {
    total_len: u64,
    present_bytes: u64,
    unit_range: Option<(u32, u32)>,
    all_present: bool,
    path: PathBuf,
    generation: u64,
}

impl PagerCache {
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

    /// Read `[offset, offset + len)` directly from already-present fetch units in the local sparse
    /// cache file WITHOUT pinning `blob_id`, charging any job/tenant budget, or triggering any
    /// upstream S3 fetch.
    ///
    /// Returns `Ok(None)` if `blob_id` is not cached or any unit covering `[offset, offset + len)`
    /// is not yet present. On a hit, returns `Ok(Some((bytes, total_len)))`.
    pub fn read_cached_range(
        &self,
        blob_id: &BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Option<(Vec<u8>, u64)>, PagerError> {
        let _alg = blob_id
            .tag
            .algorithm()
            .map_err(|e| PagerError::InvalidRequest(format!("invalid BlobId tag: {e}")))?;
        let unit_bytes = self.config.fetch_unit_bytes as u64;
        let len_u64 = len as u64;

        for _attempt in 0..MAX_RESOLVE_RETRIES {
            let hit = {
                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(hit) = check_fast_hit(&guard, blob_id, offset, len_u64, unit_bytes)?
                else {
                    return Ok(None);
                };
                if !hit.all_present {
                    return Ok(None);
                }
                hit
            };

            if len == 0 {
                return Ok(Some((Vec::new(), hit.total_len)));
            }

            let opened = open_shared(&hit.path);
            self.step(Step::Opened);
            if let Err(ref err) = opened
                && err.kind() == ErrorKind::WouldBlock
            {
                self.detach_leased_file(blob_id, Some(hit.generation));
                continue;
            }

            let (file, _locked) = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let still_live = guard
                    .entries
                    .get(blob_id)
                    .is_some_and(|e| e.generation == hit.generation);
                if !still_live {
                    continue;
                }
                let opened_file = opened?;
                let tick = guard.next_tick();
                if let Some(entry) = guard.entries.get_mut(blob_id) {
                    entry.last_access = tick;
                }
                opened_file
            };

            let mut buf = vec![0u8; len];
            read_exact_at_offset(&file, &mut buf, offset)?;
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(Some((buf, hit.total_len)));
        }

        Err(PagerError::Io(std::io::Error::other(
            "cache file was replaced repeatedly during read_cached_range",
        )))
    }

    /// Read the full bytes of `blob_id` from the local sparse cache ONLY if the entire blob is
    /// already present. Never triggers an upstream fetch or pins/charges any job.
    pub fn read_cached_blob(&self, blob_id: &BlobId) -> Result<Option<Vec<u8>>, PagerError> {
        let total_len = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = guard.entries.get(blob_id) else {
                return Ok(None);
            };
            entry.presence.total_len
        };
        let len = usize::try_from(total_len)
            .map_err(|_| PagerError::InvalidRequest("cached blob length exceeds usize".into()))?;
        Ok(self
            .read_cached_range(blob_id, 0, len)?
            .map(|(bytes, _)| bytes))
    }

    /// Prefetch `[offset, offset + len)` of `blob_id` into the cache without permanently pinning
    /// the blob to any sandbox.
    pub fn prefetch_range(&self, blob_id: BlobId, offset: u64, len: u64) -> Result<(), PagerError> {
        let _ = self.resolve_internal(None, blob_id, offset, len)?;
        Ok(())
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

    pub(super) fn commit_unit(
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

#[cfg(unix)]
fn read_exact_at_offset(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    file.read_exact_at(buf, offset)
}

#[cfg(not(unix))]
fn read_exact_at_offset(mut file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(buf)
}
