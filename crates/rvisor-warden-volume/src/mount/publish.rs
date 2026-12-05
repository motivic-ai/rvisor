use std::collections::HashMap;
use std::ops::Range;

use crate::cache::{
    ActiveFileLease, CommittedExtent, DirtyPageSnapshot, InodeCacheEntry, MAX_EXTENT_UPLOAD_BYTES,
    PAGE_SIZE,
};
use crate::error::VolumeClientError;
use crate::proto::{
    BlobSlice, DirLeaseEpoch, EXTENT_ALIGN, Extent, ExtentBacking, ExtentDelta, ExtentVersion,
    HeldLease, InodeAttr, InodeId, LeaseEpoch, LeaseMode, VolumeRequest, VolumeResponse,
};
use crate::transport::{BlobReader, BlobUploader, VolumeTransport};

use super::recall_state::{InFlightAcquireGuard, LeaseTarget, PendingRelease, ReleaseOutcome};
use super::{ExtentConflictPolicy, SharedVolumeMount, now_unix_ms};

/// Statistics returned from an internal publish operation.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct PublishStats {
    pub(super) chunks_published: usize,
    pub(super) bytes_published: u64,
    pub(super) progress_reports_sent: usize,
}

/// One coalesced [`ExtentDelta`] produced by `upload_dirty_snapshots`, paired with the
/// contiguous slice range of constituent [`DirtyPageSnapshot`]s.
pub(super) struct UploadedExtentRun {
    pub(super) delta: ExtentDelta,
    pub(super) snap_range: Range<usize>,
}

pub(super) fn build_committed_extents(
    runs: Vec<UploadedExtentRun>,
    snaps: &[DirtyPageSnapshot],
    version_for_run: impl Fn(&ExtentDelta, &[DirtyPageSnapshot]) -> ExtentVersion,
) -> Vec<CommittedExtent> {
    let mut committed = Vec::with_capacity(runs.len());
    for run in runs {
        let slice = &snaps[run.snap_range];
        let version = version_for_run(&run.delta, slice);
        let total_bytes: usize = slice.iter().map(|s| s.bytes.len()).sum();
        let mut bytes = Vec::with_capacity(total_bytes);
        let mut pages = Vec::with_capacity(slice.len());
        for snap in slice {
            bytes.extend_from_slice(&snap.bytes);
            pages.push((snap.file_offset, snap.write_gen));
        }
        committed.push(CommittedExtent {
            extent: Extent {
                file_offset: run.delta.file_offset,
                len: run.delta.len,
                backing: run.delta.backing,
                version,
            },
            bytes,
            pages,
        });
    }
    committed
}

impl<T: VolumeTransport, U: BlobUploader, R: BlobReader> SharedVolumeMount<T, U, R> {
    // -----------------------------------------------------------------------
    // Internal helpers (zero locks held across transport / blob I/O)
    // -----------------------------------------------------------------------

    pub(super) fn rpc(&self, req: VolumeRequest) -> Result<VolumeResponse, VolumeClientError> {
        let res = self.session.call(req);
        self.reconcile_session_revocations();
        res
    }

    pub(super) fn rpc_reporting_disconnect(
        &self,
        req: VolumeRequest,
    ) -> (Result<VolumeResponse, VolumeClientError>, bool) {
        let outcome = self.session.call_reporting_disconnect(req);
        self.reconcile_session_revocations();
        outcome
    }

    pub(super) fn reconcile_session_revocations(&self) {
        let revoked = self.session.drain_revoked_leases();
        if !revoked.is_empty() {
            self.apply_revoked_leases(&revoked);
        }
    }

    pub(super) fn apply_revoked_leases(&self, revoked: &[HeldLease]) {
        for &lease in revoked {
            match lease {
                HeldLease::File { inode, epoch, .. } => {
                    let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = cache.inodes.get_mut(&inode)
                        && entry.lease.is_none_or(|l| l.epoch == epoch)
                    {
                        entry.mark_lease_revoked_preserve_dirty();
                    }
                }
                HeldLease::Dir { dir_inode, epoch } => {
                    let removed = self.dir_leases.remove_lease_if_epoch(dir_inode, epoch);
                    let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    for ino in removed {
                        if let Some(entry) = cache.inodes.get_mut(&ino) {
                            entry.created_under_dir_lease = None;
                        }
                    }
                }
            }
        }
    }

    pub(super) fn fetch_remaining_extents(
        &self,
        inode: InodeId,
        mut extents: Vec<Extent>,
        mut size: u64,
        mut has_more: bool,
    ) -> Result<(u64, Vec<Extent>), VolumeClientError> {
        while has_more {
            let Some(after_offset) = extents.last().map(|e| e.file_offset) else {
                return Err(VolumeClientError::InconsistentState(
                    "extent pagination returned empty page with has_more=true".into(),
                ));
            };
            let resp = self.rpc(VolumeRequest::GetExtents {
                inode,
                after_offset: Some(after_offset),
                max_bytes: 0,
            })?;
            let (page_size, page, next_has_more) = match resp {
                VolumeResponse::Extents {
                    size,
                    extents,
                    has_more,
                } => (size, extents, has_more),
                _ => return Err(VolumeClientError::UnexpectedResponse("Extents")),
            };
            if page.is_empty() && next_has_more {
                return Err(VolumeClientError::InconsistentState(
                    "GetExtents returned empty page with has_more=true".into(),
                ));
            }
            let mut prev = after_offset;
            for ext in &page {
                if ext.file_offset <= prev {
                    return Err(VolumeClientError::InconsistentState(format!(
                        "GetExtents page offset {} is not strictly ascending above {prev}",
                        ext.file_offset
                    )));
                }
                prev = ext.file_offset;
            }
            size = page_size;
            extents.extend(page);
            has_more = next_has_more;
        }
        extents.retain(|e| e.file_offset < size);
        Ok((size, extents))
    }

    pub(super) fn fetch_getattr(
        &self,
        inode: InodeId,
    ) -> Result<(InodeAttr, Vec<Extent>), VolumeClientError> {
        let resp = self.rpc(VolumeRequest::Getattr { inode })?;
        let (mut attr, extents, has_more_extents) = match resp {
            VolumeResponse::Getattr {
                attr,
                extents,
                has_more_extents,
            } => (attr, extents, has_more_extents),
            _ => return Err(VolumeClientError::UnexpectedResponse("Getattr")),
        };
        if has_more_extents {
            let (size, all_extents) =
                self.fetch_remaining_extents(inode, extents, attr.size, true)?;
            attr.size = size;
            Ok((attr, all_extents))
        } else {
            Ok((attr, extents))
        }
    }

    pub(super) fn update_cached_attr_only(&self, attr: &InodeAttr) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .inodes
            .entry(attr.inode)
            .and_modify(|e| {
                e.attr = attr.clone();
                if !e.has_unpublished_state() {
                    e.local_size = attr.size;
                }
            })
            .or_insert_with(|| InodeCacheEntry::new(attr.clone(), Vec::new()));
    }

    /// Evict local cache and tracked lease state for an inode deleted on the service
    /// (by `Unlink` or a replacing `Rename`).
    ///
    /// If an open handle or writable shared mapping still references `inode` on this mount,
    /// preserves the cache entry and marks it `unlinked` so still-open descriptors continue to
    /// read buffered dirty data until closed without attempting to publish.
    pub(super) fn evict_deleted_inode(&self, inode: InodeId) {
        let keep_for_open_handle = {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.inodes.get_mut(&inode)
                && !entry.is_unreferenced()
            {
                entry.created_under_dir_lease = None;
                entry.unlinked = true;
                true
            } else {
                cache.inodes.remove(&inode);
                false
            }
        };
        if keep_for_open_handle {
            return;
        }
        self.session.untrack_file_lease(inode);
        let removed_dir_files = self.dir_leases.remove_lease(inode);
        self.session.untrack_dir_lease(inode);
        if !removed_dir_files.is_empty() {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            for file_ino in removed_dir_files {
                if let Some(entry) = cache.inodes.get_mut(&file_ino) {
                    entry.created_under_dir_lease = None;
                }
            }
        }
    }

    pub(super) fn read_backing(
        &self,
        backing: &ExtentBacking,
    ) -> Result<Vec<u8>, VolumeClientError> {
        match backing {
            ExtentBacking::Blob(slice) => {
                self.reader
                    .read_extent(&slice.blob_id, slice.offset, slice.len)
            }
            ExtentBacking::External(ext) => self.reader.read_external_extent(ext),
        }
    }

    pub(super) fn send_acquire_file_lease_once(
        &self,
        inode: InodeId,
        mode: LeaseMode,
    ) -> Result<(LeaseMode, LeaseEpoch, u64, Vec<Extent>), VolumeClientError> {
        let target = LeaseTarget::File(inode);
        let observed_seq = self.orphan_seq();
        let (raw_res, dropped_after_disconnect) =
            self.rpc_reporting_disconnect(VolumeRequest::AcquireLease { inode, mode });
        let res = match raw_res {
            Ok(VolumeResponse::LeaseGranted {
                epoch,
                size,
                extents,
                has_more_extents,
            }) => Ok((mode, epoch, size, extents, has_more_extents)),
            Ok(VolumeResponse::LeasePendingRecall { holder_job_id }) => {
                Err(VolumeClientError::LeasePendingRecall {
                    inode,
                    holder_job_id,
                })
            }
            Ok(_) => Err(VolumeClientError::UnexpectedResponse("LeaseGranted")),
            Err(VolumeClientError::LeasePendingRecall { holder_job_id, .. }) => {
                Err(VolumeClientError::LeasePendingRecall {
                    inode,
                    holder_job_id,
                })
            }
            Err(err) => Err(err),
        };
        match res {
            Ok((granted_mode, epoch, size, extents, has_more_extents)) => {
                self.session.track_file_lease(inode, granted_mode, epoch);
                self.clear_possible_orphan_on_acquire(target, observed_seq);
                if has_more_extents {
                    let (final_size, all_extents) =
                        self.fetch_remaining_extents(inode, extents, size, true)?;
                    Ok((granted_mode, epoch, final_size, all_extents))
                } else {
                    Ok((granted_mode, epoch, size, extents))
                }
            }
            Err(err) => {
                if dropped_after_disconnect || err.acquire_may_have_been_applied() {
                    self.record_possible_orphan(target);
                }
                Err(err)
            }
        }
    }

    /// Acquire a file write lease (trying `Exclusive` then falling back to `SharedWrite` when
    /// `requested_mode` is `None` and exclusive is contended).
    pub(super) fn acquire_write_lease(
        &self,
        inode: InodeId,
        requested_mode: Option<LeaseMode>,
        _acquire_guard: &InFlightAcquireGuard<'_>,
    ) -> Result<(LeaseMode, LeaseEpoch, u64, Vec<Extent>), VolumeClientError> {
        {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache
                .inodes
                .get(&inode)
                .and_then(|e| e.lease)
                .is_some_and(|l| l.recalling)
            {
                return Err(VolumeClientError::LeasePendingRecall {
                    inode,
                    holder_job_id: self.config.job_id,
                });
            }
        }
        self.flush_pending_releases_for_target(LeaseTarget::File(inode))?;

        let first_mode = requested_mode.unwrap_or(LeaseMode::Exclusive);
        let res = match self.send_acquire_file_lease_once(inode, first_mode) {
            Ok(granted) => Ok(granted),
            Err(VolumeClientError::LeasePendingRecall { .. })
                if requested_mode.is_none() && first_mode == LeaseMode::Exclusive =>
            {
                self.send_acquire_file_lease_once(inode, LeaseMode::SharedWrite)
            }
            Err(err) => Err(err),
        };
        if res.is_ok() {
            self.notify_lease_waiter();
        }
        res
    }

    /// Pack dirty page snapshots contiguously into one `upload_extent_data` call and return
    /// coalesced [`UploadedExtentRun`] descriptors referencing slices of the uploaded blob.
    pub(super) fn upload_dirty_snapshots(
        &self,
        snaps: &[DirtyPageSnapshot],
    ) -> Result<Vec<UploadedExtentRun>, VolumeClientError> {
        if snaps.is_empty() {
            return Ok(Vec::new());
        }

        let mut runs: Vec<UploadedExtentRun> = Vec::new();
        let mut batch_start = 0usize;

        while batch_start < snaps.len() {
            let mut batch_end = batch_start;
            let mut batch_len = 0usize;
            while batch_end < snaps.len() {
                let page_len = snaps[batch_end].bytes.len();
                if batch_end > batch_start
                    && batch_len.saturating_add(page_len) > MAX_EXTENT_UPLOAD_BYTES
                {
                    break;
                }
                batch_len = batch_len.saturating_add(page_len);
                batch_end += 1;
            }

            let mut packed = Vec::with_capacity(batch_len);
            for snap in &snaps[batch_start..batch_end] {
                packed.extend_from_slice(&snap.bytes);
            }

            let (blob_id, base_offset, uploaded_len) = self.uploader.upload_extent_data(&packed)?;
            if (uploaded_len as usize) < batch_len {
                return Err(VolumeClientError::BlobIo(format!(
                    "uploader returned short slice {uploaded_len} < {batch_len}"
                )));
            }

            let mut rel = 0u32;
            let batch_run_start = runs.len();
            for (rel_idx, snap) in snaps[batch_start..batch_end].iter().enumerate() {
                let idx = batch_start + rel_idx;
                let len_u32 = u32::try_from(snap.bytes.len()).map_err(|_| {
                    VolumeClientError::InvalidArgument("dirty page exceeds u32".into())
                })?;
                let slice_off = base_offset.checked_add(rel).ok_or_else(|| {
                    VolumeClientError::BlobIo("blob slice offset overflow".into())
                })?;
                let coalesced = if runs.len() > batch_run_start
                    && let Some(last) = runs.last_mut()
                    && let ExtentBacking::Blob(ref mut blob) = last.delta.backing
                    && last.delta.file_offset.checked_add(last.delta.len) == Some(snap.file_offset)
                    && blob.offset.checked_add(blob.len) == Some(slice_off)
                    && let Some(new_blob_len) = blob.len.checked_add(len_u32)
                {
                    blob.len = new_blob_len;
                    last.delta.len = u64::from(new_blob_len);
                    last.snap_range.end = idx + 1;
                    true
                } else {
                    false
                };
                if !coalesced {
                    runs.push(UploadedExtentRun {
                        delta: ExtentDelta {
                            file_offset: snap.file_offset,
                            len: u64::from(len_u32),
                            backing: ExtentBacking::Blob(BlobSlice {
                                blob_id,
                                offset: slice_off,
                                len: len_u32,
                            }),
                        },
                        snap_range: idx..idx + 1,
                    });
                }
                rel = rel.checked_add(len_u32).ok_or_else(|| {
                    VolumeClientError::BlobIo("blob slice length overflow".into())
                })?;
            }

            batch_start = batch_end;
        }

        Ok(runs)
    }

    /// Core publish implementation supporting both full single-shot publish and bounded
    /// chunked publish with `ReportRecallProgress` heartbeats (`B:F16.3`).
    pub(super) fn publish_inode_internal(
        &self,
        inode: InodeId,
        chunk_limit: usize,
        emit_recall_progress: bool,
    ) -> Result<PublishStats, VolumeClientError> {
        // If this file's creation is still pending inside a directory lease batch, flush that
        // directory batch first (which uploads & commits its dirty extents inside CreateFile).
        if let Some(root_dir) = self.dir_leases.unpublished_file_root(inode) {
            self.flush_dir_batch(root_dir)?;
        }

        // Check whether any unpublished state exists and whether we hold a lease.
        let (needs_publish, has_dirty, has_trailing_size, existing_epoch) = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = cache.inodes.get(&inode) else {
                return Ok(PublishStats::default());
            };
            (
                entry.needs_publish(),
                entry.has_dirty_data(),
                entry.pending_trailing_truncate && entry.local_size > entry.attr.size,
                entry.lease.map(|l| l.epoch),
            )
        };
        if !needs_publish {
            return Ok(PublishStats::default());
        }
        if !has_dirty && !has_trailing_size {
            // `needs_publish()` is true without dirty pages or a pending post-create size
            // extension only when `unpublished_size` is set on a non-unlinked file whose
            // directory lease was lost before the file was ever published. Never send a
            // size-changing RPC for it; leave `unpublished_size` set so `sync_mount` /
            // `flush_all_and_release_idle` report the lost inode.
            return Err(VolumeClientError::InconsistentState(format!(
                "inode {inode} has unpublished local size after directory lease loss"
            )));
        }

        // If unleased (e.g. clone-inherited dirty data or post-revocation dirty data), acquire
        // a fresh lease and immediately validate any strict base-extent versions (`A:F9.4`).
        let mut acquired_ephemeral_lease = false;
        let lease_epoch = match existing_epoch {
            Some(ep) => ep,
            None => {
                let acquire_guard = InFlightAcquireGuard::try_enter(
                    &self.recall_state,
                    LeaseTarget::File(inode),
                    self.config.job_id,
                )?;
                let (mode, ep, _size, extents) =
                    match self.acquire_write_lease(inode, None, &acquire_guard) {
                        Ok(res) => res,
                        Err(err) => {
                            drop(acquire_guard);
                            let _ = self.release_file_lease_guarded(inode, None, false, true);
                            return Err(err);
                        }
                    };
                acquired_ephemeral_lease = true;

                // Fast check against server extent versions returned by AcquireLease before
                // spending any blob upload bandwidth on a stale clone publish!
                let conflict = {
                    let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = cache.inodes.get(&inode) {
                        let mut server_vers: HashMap<u64, u64> = HashMap::new();
                        for ext in &extents {
                            let mut off = ext.file_offset;
                            let end = ext.file_offset.saturating_add(ext.len);
                            while off < end {
                                server_vers.insert(off, ext.version);
                                off = off.saturating_add(EXTENT_ALIGN);
                            }
                        }
                        entry.dirty_pages.iter().find_map(|(&off, p)| {
                            let must_fail_closed = p.strict_version_check
                                || self.config.extent_conflict_policy
                                    == ExtentConflictPolicy::FailClosed
                                || (self.config.extent_conflict_policy
                                    == ExtentConflictPolicy::RebaseSubPage
                                    && !p.can_subpage_rebase());
                            if must_fail_closed {
                                let actual = server_vers.get(&off).copied().unwrap_or(0);
                                if actual != p.base_version {
                                    return Some((off, p.base_version, actual));
                                }
                            }
                            None
                        })
                    } else {
                        None
                    }
                };

                if let Some((file_offset, expected, actual)) = conflict {
                    drop(acquire_guard);
                    let _ = self.release_file_lease_guarded(inode, Some(ep), false, true);
                    return Err(VolumeClientError::ExtentVersionConflict {
                        inode,
                        file_offset,
                        expected,
                        actual,
                    });
                }

                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                let mut active_ep = ep;
                if let Some(entry) = cache.inodes.get_mut(&inode) {
                    if entry.lease.is_some_and(|l| l.recalling && l.epoch >= ep) {
                        return Err(VolumeClientError::LeasePendingRecall {
                            inode,
                            holder_job_id: self.config.job_id,
                        });
                    }
                    if let Some(existing) = entry.lease
                        && existing.epoch >= ep
                    {
                        active_ep = existing.epoch;
                        acquired_ephemeral_lease = false;
                    } else {
                        entry.lease = Some(ActiveFileLease {
                            mode,
                            epoch: ep,
                            recalling: false,
                        });
                        entry.lease_revoked = false;
                    }
                }
                active_ep
            }
        };

        let mut stats = PublishStats::default();
        let mut rebase_attempts = 0usize;
        let always_enforce_versions =
            self.config.extent_conflict_policy != ExtentConflictPolicy::LastPublishWins;
        let max_frame_len = self.session.transport().max_frame_len();
        loop {
            let (chunk, mtime_unix_ms) = {
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                let Some(entry) = cache.inodes.get_mut(&inode) else {
                    break;
                };
                let chunk = match entry.snapshot_dirty_chunk_for_publish_bounded(
                    chunk_limit,
                    always_enforce_versions,
                    max_frame_len,
                ) {
                    Ok(chunk) => chunk,
                    Err(err) => {
                        drop(cache);
                        if acquired_ephemeral_lease {
                            self.release_ephemeral_lease(inode, lease_epoch);
                        }
                        return Err(err.into());
                    }
                };
                let mtime = entry.dirty_mtime_unix_ms.unwrap_or_else(now_unix_ms);
                (chunk, mtime)
            };

            if chunk.is_empty() {
                break;
            }

            let chunk_bytes: u64 = chunk.iter().map(|s| s.bytes.len() as u64).sum();
            let runs = match self.upload_dirty_snapshots(&chunk) {
                Ok(runs) => runs,
                Err(err) => {
                    if acquired_ephemeral_lease {
                        self.release_ephemeral_lease(inode, lease_epoch);
                    }
                    return Err(err);
                }
            };
            let deltas: Vec<ExtentDelta> = runs.iter().map(|r| r.delta.clone()).collect();

            let enforce_versions =
                always_enforce_versions || chunk.iter().any(|s| s.strict_version_check);
            let expected_base_versions = if enforce_versions {
                Some(
                    chunk
                        .iter()
                        .map(|s| (s.file_offset, s.base_version))
                        .collect::<Vec<_>>(),
                )
            } else {
                None
            };

            let publish_res = self.rpc(VolumeRequest::Publish {
                inode,
                lease_epoch,
                deltas,
                mtime_unix_ms,
                expected_base_versions,
            });

            match publish_res {
                Ok(VolumeResponse::Publish {
                    new_size,
                    committed_versions,
                }) => {
                    rebase_attempts = 0;
                    let ver_map: HashMap<u64, u64> = committed_versions.into_iter().collect();
                    let committed = build_committed_extents(runs, &chunk, |delta, slice| {
                        ver_map.get(&delta.file_offset).copied().unwrap_or_else(|| {
                            slice
                                .iter()
                                .map(|s| s.base_version)
                                .max()
                                .unwrap_or(0)
                                .saturating_add(1)
                        })
                    });

                    let bytes_remaining = {
                        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(entry) = cache.inodes.get_mut(&inode) {
                            entry.mark_published(committed, new_size, mtime_unix_ms);
                            entry.dirty_bytes()
                        } else {
                            0
                        }
                    };

                    stats.chunks_published += 1;
                    stats.bytes_published = stats.bytes_published.saturating_add(chunk_bytes);

                    if emit_recall_progress {
                        let progress_res = self.rpc(VolumeRequest::ReportRecallProgress {
                            inode,
                            epoch: lease_epoch,
                            bytes_remaining,
                        });
                        match progress_res {
                            Ok(VolumeResponse::Unit) => {
                                stats.progress_reports_sent += 1;
                            }
                            Ok(_) => {
                                if acquired_ephemeral_lease {
                                    self.release_ephemeral_lease(inode, lease_epoch);
                                }
                                return Err(VolumeClientError::UnexpectedResponse("Unit"));
                            }
                            Err(err) if err.is_stale_lease_epoch() => {
                                {
                                    let mut cache =
                                        self.cache.lock().unwrap_or_else(|e| e.into_inner());
                                    if let Some(entry) = cache.inodes.get_mut(&inode)
                                        && entry.lease.is_none_or(|l| l.epoch == lease_epoch)
                                    {
                                        entry.mark_lease_revoked_preserve_dirty();
                                    }
                                }
                                self.session.untrack_file_lease_epoch(inode, lease_epoch);
                                return Err(VolumeClientError::StaleLeaseEpoch {
                                    inode,
                                    expected: None,
                                    provided: lease_epoch,
                                });
                            }
                            Err(err) => {
                                if acquired_ephemeral_lease {
                                    self.release_ephemeral_lease(inode, lease_epoch);
                                }
                                return Err(err);
                            }
                        }
                    }

                    if bytes_remaining == 0 {
                        break;
                    }
                }
                Ok(_) => {
                    if acquired_ephemeral_lease {
                        self.release_ephemeral_lease(inode, lease_epoch);
                    }
                    return Err(VolumeClientError::UnexpectedResponse("Publish"));
                }
                Err(err) if err.is_stale_lease_epoch() => {
                    {
                        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(entry) = cache.inodes.get_mut(&inode)
                            && entry.lease.is_none_or(|l| l.epoch == lease_epoch)
                        {
                            entry.mark_lease_revoked_preserve_dirty();
                        }
                    }
                    self.session.untrack_file_lease_epoch(inode, lease_epoch);
                    return Err(VolumeClientError::StaleLeaseEpoch {
                        inode,
                        expected: None,
                        provided: lease_epoch,
                    });
                }
                Err(err @ VolumeClientError::ExtentVersionConflict { .. })
                    if self.config.extent_conflict_policy
                        == ExtentConflictPolicy::RebaseSubPage
                        && rebase_attempts < self.config.max_conflict_rebase_retries
                        && chunk.iter().all(|s| s.can_subpage_rebase) =>
                {
                    rebase_attempts += 1;
                    if let Err(rebase_err) = self.rebase_conflicting_chunk(inode, &chunk) {
                        if acquired_ephemeral_lease {
                            self.release_ephemeral_lease(inode, lease_epoch);
                        }
                        return Err(rebase_err);
                    }
                    let _ = err;
                }
                Err(err) => {
                    if acquired_ephemeral_lease {
                        self.release_ephemeral_lease(inode, lease_epoch);
                    }
                    return Err(err);
                }
            }
        }

        // If a split `CreateFile` had a trailing local truncate extending past the last dirty
        // page, publish that final size via `Truncate` under the active lease.
        let pending_truncate = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.inodes.get(&inode).and_then(|entry| {
                if entry.pending_trailing_truncate
                    && entry.local_size > entry.attr.size
                    && !entry.unlinked
                {
                    Some((
                        entry.local_size,
                        entry.dirty_mtime_unix_ms.unwrap_or_else(now_unix_ms),
                    ))
                } else {
                    None
                }
            })
        };
        if let Some((target_size, mtime_unix_ms)) = pending_truncate {
            match self.rpc(VolumeRequest::Truncate {
                inode,
                new_size: target_size,
                lease_epoch: Some(lease_epoch),
                mtime_unix_ms,
            }) {
                Ok(VolumeResponse::Attr { attr }) => {
                    let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = cache.inodes.get_mut(&inode) {
                        entry.attr = attr;
                        entry.local_size = entry.local_size.max(entry.attr.size);
                        if entry.local_size == entry.attr.size {
                            entry.unpublished_size = false;
                            entry.pending_trailing_truncate = false;
                        }
                        if !entry.has_unpublished_state() {
                            entry.dirty_mtime_unix_ms = None;
                        }
                    }
                }
                Ok(_) => {
                    if acquired_ephemeral_lease {
                        self.release_ephemeral_lease(inode, lease_epoch);
                    }
                    return Err(VolumeClientError::UnexpectedResponse("Attr"));
                }
                Err(err) if err.is_stale_lease_epoch() => {
                    {
                        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(entry) = cache.inodes.get_mut(&inode)
                            && entry.lease.is_none_or(|l| l.epoch == lease_epoch)
                        {
                            entry.mark_lease_revoked_preserve_dirty();
                        }
                    }
                    self.session.untrack_file_lease_epoch(inode, lease_epoch);
                    return Err(VolumeClientError::StaleLeaseEpoch {
                        inode,
                        expected: None,
                        provided: lease_epoch,
                    });
                }
                Err(err) => {
                    if acquired_ephemeral_lease {
                        self.release_ephemeral_lease(inode, lease_epoch);
                    }
                    return Err(err);
                }
            }
        }

        if acquired_ephemeral_lease {
            self.release_file_lease_if_idle(inode, Some(lease_epoch))?;
        }

        Ok(stats)
    }

    /// Release an ephemeral lease acquired during an unleased publish that failed.
    pub(super) fn release_ephemeral_lease(&self, inode: InodeId, lease_epoch: LeaseEpoch) {
        if let Ok(Some(ReleaseOutcome::StaleEpoch)) =
            self.release_file_lease_guarded(inode, Some(lease_epoch), false, false)
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.inodes.get_mut(&inode)
                && entry.lease.is_none_or(|l| l.epoch == lease_epoch)
            {
                entry.mark_lease_revoked_preserve_dirty();
            }
        }
    }

    /// Fetch latest server attributes and extent bytes for any dirty pages in `chunk` whose
    /// extent version advanced, and rebase ONLY this client's recorded local byte ranges
    /// (`dirty_ranges`) on top of the fresh server bytes without holding any lock across I/O.
    pub(super) fn rebase_conflicting_chunk(
        &self,
        inode: InodeId,
        chunk: &[DirtyPageSnapshot],
    ) -> Result<(), VolumeClientError> {
        struct PendingPageRebase {
            page_offset: u64,
            old_base_version: u64,
            server_version: u64,
            ext_offset: Option<u64>,
            inline_bytes: Option<(Vec<u8>, usize)>,
        }

        let (attr, extents) = self.fetch_getattr(inode)?;

        let mut pending_pages: Vec<PendingPageRebase> = Vec::new();
        let mut to_fetch: HashMap<(u64, u64), ExtentBacking> = HashMap::new();

        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = cache.inodes.get_mut(&inode) else {
                return Ok(());
            };
            entry.apply_revalidated(attr, extents);

            for snap in chunk {
                let Some(dirty) = entry.dirty_pages.get(&snap.file_offset) else {
                    continue;
                };
                let server_ver = entry.base_version_at(snap.file_offset);
                if server_ver == dirty.base_version {
                    continue;
                }
                if !dirty.can_subpage_rebase() {
                    return Err(VolumeClientError::ExtentVersionConflict {
                        inode,
                        file_offset: snap.file_offset,
                        expected: dirty.base_version,
                        actual: server_ver,
                    });
                }

                if dirty.covers_full_page() {
                    pending_pages.push(PendingPageRebase {
                        page_offset: snap.file_offset,
                        old_base_version: dirty.base_version,
                        server_version: server_ver,
                        ext_offset: None,
                        inline_bytes: Some((Vec::new(), 0)),
                    });
                } else if let Some(clean) = entry.find_clean_extent_covering(snap.file_offset) {
                    let ext_off = clean.extent.file_offset;
                    let ext_len = clean.extent.len;
                    if let Some(ref cached_bytes) = clean.bytes {
                        let rel = (snap.file_offset - ext_off) as usize;
                        let avail = (ext_len as usize)
                            .saturating_sub(rel)
                            .min(cached_bytes.len().saturating_sub(rel))
                            .min(PAGE_SIZE);
                        pending_pages.push(PendingPageRebase {
                            page_offset: snap.file_offset,
                            old_base_version: dirty.base_version,
                            server_version: server_ver,
                            ext_offset: Some(ext_off),
                            inline_bytes: Some((cached_bytes[rel..rel + avail].to_vec(), avail)),
                        });
                    } else {
                        to_fetch
                            .entry((ext_off, server_ver))
                            .or_insert_with(|| clean.extent.backing.clone());
                        pending_pages.push(PendingPageRebase {
                            page_offset: snap.file_offset,
                            old_base_version: dirty.base_version,
                            server_version: server_ver,
                            ext_offset: Some(ext_off),
                            inline_bytes: None,
                        });
                    }
                } else {
                    // Server extent was truncated/removed (sparse hole, version 0).
                    pending_pages.push(PendingPageRebase {
                        page_offset: snap.file_offset,
                        old_base_version: dirty.base_version,
                        server_version: 0,
                        ext_offset: None,
                        inline_bytes: Some((Vec::new(), 0)),
                    });
                }
            }
        }

        // Fetch any uncached clean extent backings with zero locks held.
        let mut fetched_map: HashMap<(u64, u64), Vec<u8>> = HashMap::with_capacity(to_fetch.len());
        for ((ext_off, server_ver), backing) in to_fetch {
            let bytes = self.read_backing(&backing)?;
            fetched_map.insert((ext_off, server_ver), bytes);
        }

        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = cache.inodes.get_mut(&inode) else {
            return Ok(());
        };
        for (&(ext_off, server_ver), bytes) in &fetched_map {
            entry.populate_clean_bytes(ext_off, server_ver, bytes.clone());
        }
        for plan in pending_pages {
            if let Some((bytes, len)) = plan.inline_bytes {
                entry.rebase_dirty_page(
                    plan.page_offset,
                    plan.old_base_version,
                    &bytes,
                    len,
                    plan.server_version,
                );
            } else if let Some(ext_off) = plan.ext_offset
                && let Some(ext_bytes) = fetched_map.get(&(ext_off, plan.server_version))
            {
                let rel = (plan.page_offset - ext_off) as usize;
                let avail = ext_bytes.len().saturating_sub(rel).min(PAGE_SIZE);
                let slice = if rel < ext_bytes.len() {
                    &ext_bytes[rel..rel + avail]
                } else {
                    &[]
                };
                entry.rebase_dirty_page(
                    plan.page_offset,
                    plan.old_base_version,
                    slice,
                    avail,
                    plan.server_version,
                );
            }
        }
        Ok(())
    }

    pub(super) fn clear_recalling_flag(&self, inode: InodeId, epoch: LeaseEpoch) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.inodes.get_mut(&inode)
            && let Some(ref mut lease) = entry.lease
            && lease.epoch == epoch
        {
            lease.recalling = false;
        }
    }

    /// Release the file lease on `inode` if no write handles, writable shared mappings,
    /// local locks, dirty pages, in-flight acquires, or active/waiting recalls remain.
    pub(super) fn maybe_release_idle_lease(&self, inode: InodeId) -> Result<(), VolumeClientError> {
        self.release_file_lease_if_idle(inode, None)
    }

    /// Release the file lease on `inode` only if no acquire is in flight for it, no recall is
    /// active or waiting for it, and the cached inode is idle (or absent when `expected_epoch`
    /// is `Some(epoch)` for an acquired-but-uninstalled epoch).
    pub(super) fn release_file_lease_if_idle(
        &self,
        inode: InodeId,
        expected_epoch: Option<LeaseEpoch>,
    ) -> Result<(), VolumeClientError> {
        let _ = self.release_file_lease_guarded(inode, expected_epoch, true, false)?;
        Ok(())
    }

    /// Release a file lease under `cache` -> `recall_state` only if no acquire is in flight for
    /// `inode`, no recall is active or waiting for `inode`, and the cached inode state permits it.
    ///
    /// - `require_idle`: requires `open_write_handles == 0` and `!needs_publish()` (used by
    ///   `maybe_release_idle_lease` and `open`'s `fetch_getattr` error path). When `false`,
    ///   ephemeral-lease cleanup on publish failure (`publish_inode_internal` /
    ///   `release_ephemeral_lease`) is allowed despite dirty data or pre-existing open handles,
    ///   while concurrent acquires, active/waiting recalls, writable shared mappings, local locks,
    ///   and newer/recalling lease epochs still block release.
    /// - `require_uninstalled_lease`: requires `entry.lease.is_none()` when the inode is cached
    ///   (used by `publish_inode_internal`'s fast-conflict path before it installs the epoch, so
    ///   a concurrent `open` that already installed the lease keeps ownership).
    pub(super) fn release_file_lease_guarded(
        &self,
        inode: InodeId,
        expected_epoch: Option<LeaseEpoch>,
        require_idle: bool,
        require_uninstalled_lease: bool,
    ) -> Result<Option<ReleaseOutcome>, VolumeClientError> {
        let target = LeaseTarget::File(inode);
        let epoch_to_release = {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let candidate = match cache.inodes.get(&inode) {
                None => expected_epoch.or_else(|| self.session.tracked_file_lease_epoch(inode)),
                Some(e) => {
                    let busy = e.writable_shared_mmaps > 0
                        || !e.local_locks.is_empty()
                        || (require_idle && (e.open_write_handles > 0 || e.needs_publish()));
                    if busy {
                        None
                    } else {
                        match (expected_epoch, e.lease) {
                            (Some(ep), None) => Some(ep),
                            (Some(ep), Some(l))
                                if !require_uninstalled_lease && l.epoch == ep && !l.recalling =>
                            {
                                Some(ep)
                            }
                            (None, Some(l)) if !require_uninstalled_lease && !l.recalling => {
                                Some(l.epoch)
                            }
                            (None, None) => self.session.tracked_file_lease_epoch(inode),
                            _ => None,
                        }
                    }
                }
            };

            if let Some(epoch) = candidate {
                let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
                if rs.has_conflicting_in_flight_acquire(target)
                    || rs.has_conflicting_active_recall(target)
                    || rs.has_conflicting_waiting_recall(target)
                {
                    None
                } else {
                    if let Some(e) = cache.inodes.get_mut(&inode)
                        && e.lease.is_some_and(|l| l.epoch == epoch)
                    {
                        e.lease = None;
                    }
                    rs.pending_releases
                        .insert(PendingRelease::File { inode, epoch });
                    Some(epoch)
                }
            } else {
                None
            }
        };

        if let Some(epoch) = epoch_to_release {
            self.session.untrack_file_lease_epoch(inode, epoch);
            let outcome = self.send_pending_release(PendingRelease::File { inode, epoch })?;
            return Ok(Some(outcome));
        }
        Ok(None)
    }

    pub(super) fn orphan_seq(&self) -> u64 {
        let rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
        rs.next_orphan_seq
    }

    pub(super) fn record_possible_orphan(&self, target: LeaseTarget) {
        let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
        rs.next_orphan_seq = rs.next_orphan_seq.saturating_add(1);
        let seq = rs.next_orphan_seq;
        rs.possible_orphans.insert(target, seq);
    }

    pub(super) fn clear_possible_orphan_on_acquire(&self, target: LeaseTarget, observed_seq: u64) {
        let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
        if rs
            .possible_orphans
            .get(&target)
            .is_some_and(|&seq| seq <= observed_seq)
        {
            rs.possible_orphans.remove(&target);
        }
    }

    pub(super) fn record_pending_release(&self, item: PendingRelease) {
        let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
        rs.pending_releases.insert(item);
    }

    pub(super) fn clear_confirmed_pending_release(
        &self,
        item: PendingRelease,
        outcome: ReleaseOutcome,
        observed_seq: u64,
    ) {
        {
            let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
            rs.pending_releases.remove(&item);
            if outcome == ReleaseOutcome::Released {
                let target = item.target();
                if rs
                    .possible_orphans
                    .get(&target)
                    .is_some_and(|&seq| seq <= observed_seq)
                {
                    rs.possible_orphans.remove(&target);
                }
            }
        }
        match item {
            PendingRelease::File { inode, epoch } => {
                self.session.clear_pending_file_release(inode, epoch);
            }
            PendingRelease::Dir { dir_inode, epoch } => {
                self.session.clear_pending_dir_release(dir_inode, epoch);
            }
        }
    }

    pub(super) fn release_file_lease_epoch(
        &self,
        inode: InodeId,
        epoch: LeaseEpoch,
    ) -> Result<ReleaseOutcome, VolumeClientError> {
        let item = PendingRelease::File { inode, epoch };
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            {
                let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
                rs.pending_releases.insert(item);
            }
            if let Some(entry) = cache.inodes.get_mut(&inode)
                && entry.lease.is_some_and(|l| l.epoch <= epoch)
            {
                if entry.needs_publish() || entry.lease.is_some_and(|l| l.epoch < epoch) {
                    entry.mark_lease_revoked_preserve_dirty();
                } else {
                    entry.lease = None;
                }
            }
        }
        self.session.untrack_file_lease_epoch(inode, epoch);
        self.send_pending_release(item)
    }

    /// Release the directory lease on `dir_inode` if its pending batch is empty, it is not
    /// flushing or draining, and no acquire or recall is active/waiting for it.
    pub(super) fn maybe_release_idle_dir_lease(
        &self,
        dir_inode: InodeId,
    ) -> Result<(), VolumeClientError> {
        let target = LeaseTarget::Dir(dir_inode);
        let removed = self
            .dir_leases
            .try_remove_if_empty_batch(dir_inode, |epoch| {
                let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
                if rs.has_conflicting_in_flight_acquire(target)
                    || rs.has_conflicting_active_recall(target)
                    || rs.has_conflicting_waiting_recall(target)
                {
                    return false;
                }
                rs.pending_releases
                    .insert(PendingRelease::Dir { dir_inode, epoch });
                true
            });
        if let Some((epoch, removed_files)) = removed {
            let _ = self.finish_release_dir_lease_epoch(dir_inode, epoch, removed_files)?;
        }
        Ok(())
    }

    pub(super) fn release_dir_lease_epoch(
        &self,
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
    ) -> Result<ReleaseOutcome, VolumeClientError> {
        let item = PendingRelease::Dir { dir_inode, epoch };
        self.record_pending_release(item);
        let removed_files = self.dir_leases.remove_lease_if_epoch(dir_inode, epoch);
        self.finish_release_dir_lease_epoch(dir_inode, epoch, removed_files)
    }

    pub(super) fn finish_release_dir_lease_epoch(
        &self,
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
        removed_files: Vec<InodeId>,
    ) -> Result<ReleaseOutcome, VolumeClientError> {
        let item = PendingRelease::Dir { dir_inode, epoch };
        self.session.untrack_dir_lease_epoch(dir_inode, epoch);
        if !removed_files.is_empty() {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            for ino in removed_files {
                if let Some(entry) = cache.inodes.get_mut(&ino) {
                    entry.created_under_dir_lease = None;
                }
            }
        }
        self.send_pending_release(item)
    }

    pub(super) fn send_pending_release(
        &self,
        item: PendingRelease,
    ) -> Result<ReleaseOutcome, VolumeClientError> {
        let req = match item {
            PendingRelease::File { inode, epoch } => VolumeRequest::ReleaseLease { inode, epoch },
            PendingRelease::Dir { dir_inode, epoch } => {
                VolumeRequest::ReleaseDirLease { dir_inode, epoch }
            }
        };
        let observed_seq = self.orphan_seq();
        match self.rpc(req) {
            Ok(VolumeResponse::Unit) => {
                self.clear_confirmed_pending_release(item, ReleaseOutcome::Released, observed_seq);
                Ok(ReleaseOutcome::Released)
            }
            Err(err) if err.is_stale_lease_epoch() => {
                self.clear_confirmed_pending_release(
                    item,
                    ReleaseOutcome::StaleEpoch,
                    observed_seq,
                );
                Ok(ReleaseOutcome::StaleEpoch)
            }
            Ok(_) => Err(VolumeClientError::UnexpectedResponse("Unit")),
            Err(err) => Err(err),
        }
    }

    pub(super) fn flush_pending_releases_for_target(
        &self,
        target: LeaseTarget,
    ) -> Result<(), VolumeClientError> {
        let pending: Vec<PendingRelease> = {
            let rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
            rs.pending_releases
                .iter()
                .copied()
                .filter(|item| match target {
                    LeaseTarget::File(_) => item.target() == target,
                    LeaseTarget::Dir(_) => matches!(item, PendingRelease::Dir { .. }),
                })
                .collect()
        };
        for item in pending {
            let _ = self.send_pending_release(item)?;
        }
        Ok(())
    }
}

pub(super) fn is_transport_wide_failure(err: &VolumeClientError) -> bool {
    err.is_transient_disconnect()
        || matches!(
            err,
            VolumeClientError::Timeout | VolumeClientError::Ring(_) | VolumeClientError::BlobIo(_)
        )
}
