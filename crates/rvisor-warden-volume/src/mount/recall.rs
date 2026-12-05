use std::time::{Duration, Instant};

use crate::cache::PAGE_SIZE;
use crate::error::VolumeClientError;
use crate::proto::{
    InodeId, LeaseEpoch, LeaseMode, MAX_WAIT_RECALLS_TIMEOUT_MS, RecallNotice, VolumeRequest,
    VolumeResponse,
};
use crate::recall::{FileRecallOutcome, RecallOutcome, SharedMmapRecallPolicy};
use crate::transport::{BlobReader, BlobUploader, VolumeTransport};

use super::SharedVolumeMount;
use super::recall_state::{
    ActiveRecallGuard, LeaseTarget, PendingRelease, ReleaseOutcome, recall_notice_key,
};

impl<T: VolumeTransport, U: BlobUploader, R: BlobReader> SharedVolumeMount<T, U, R> {
    // -----------------------------------------------------------------------
    // Lease recall handling with progress reporting (`B:F16.3`, `B:F14.3`, `B:F14.5`)
    // -----------------------------------------------------------------------

    /// Handle a file lease recall for `(inode, epoch)`.
    ///
    /// 1. Publishes dirty extents in bounded chunks (`recall_chunk_bytes`), emitting
    ///    `ReportRecallProgress(inode, epoch, bytes_remaining)` after every chunk.
    /// 2. If the service rejects a publish with `StaleLeaseEpoch`, marks the lease revoked
    ///    and preserves all unpublished dirty data locally with its original base versions.
    /// 3. Handles any active writable shared mapping according to `shared_mmap_recall_policy`.
    /// 4. Hands over all active local advisory byte-range locks via `HandoverLocks` BEFORE
    ///    releasing the lease so subsequent lock operations transition seamlessly to the service.
    /// 5. Releases the lease via `ReleaseLease`.
    pub fn handle_file_recall(
        &self,
        inode: InodeId,
        epoch: LeaseEpoch,
    ) -> Result<FileRecallOutcome, VolumeClientError> {
        let guard = ActiveRecallGuard::try_enter(
            &self.recall_state,
            &self.recall_done_cv,
            LeaseTarget::File(inode),
            self.config.job_id,
        )?;
        self.handle_file_recall_inner(inode, epoch, &guard)
    }

    pub(super) fn handle_file_recall_inner(
        &self,
        inode: InodeId,
        epoch: LeaseEpoch,
        _guard: &ActiveRecallGuard<'_>,
    ) -> Result<FileRecallOutcome, VolumeClientError> {
        let tracked = {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.inodes.get_mut(&inode).and_then(|entry| {
                let lease = entry.lease.as_mut()?;
                if lease.epoch != epoch {
                    return None;
                }
                lease.recalling = true;
                Some((lease.mode, entry.writable_shared_mmaps > 0))
            })
        };

        let Some((mode, had_shared_mmap)) = tracked else {
            return match self.release_file_lease_epoch(inode, epoch)? {
                ReleaseOutcome::Released => Ok(FileRecallOutcome::Released {
                    inode,
                    epoch,
                    chunks_published: 0,
                    bytes_published: 0,
                    progress_reports_sent: 0,
                    locks_handed_over: 0,
                    shared_mmap_revoked: false,
                }),
                ReleaseOutcome::StaleEpoch => {
                    Ok(FileRecallOutcome::AlreadyReleased { inode, epoch })
                }
            };
        };

        let chunk_size = self.config.recall_chunk_bytes.max(PAGE_SIZE);
        let stats = match self.publish_inode_internal(inode, chunk_size, true) {
            Ok(s) => s,
            Err(err) if err.is_stale_lease_epoch() => {
                let (preserved_dirty_bytes, preserved_dirty_pages) = {
                    let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    cache
                        .inodes
                        .get(&inode)
                        .map_or((0, 0), |e| (e.dirty_bytes(), e.dirty_pages.len()))
                };
                return Ok(FileRecallOutcome::RevokedPreservedDirty {
                    inode,
                    epoch,
                    preserved_dirty_bytes,
                    preserved_dirty_pages,
                });
            }
            Err(err) => {
                self.clear_recalling_flag(inode, epoch);
                return Err(err);
            }
        };

        // Handle active writable shared mapping (`B:F14.3`).
        let mut shared_mmap_revoked = false;
        if had_shared_mmap {
            match self.config.shared_mmap_recall_policy {
                SharedMmapRecallPolicy::RefuseDowngrade => {
                    self.clear_recalling_flag(inode, epoch);
                    return Err(VolumeClientError::SharedMmapRefused);
                }
                SharedMmapRecallPolicy::RevokeAfterPublish => {
                    let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = cache.inodes.get_mut(&inode) {
                        entry.writable_shared_mmaps = 0;
                        entry.shared_mmap_revoked = true;
                        shared_mmap_revoked = true;
                    }
                }
            }
        }

        // Hand over all active local advisory byte-range locks BEFORE releasing Exclusive lease.
        let mut locks_handed_over = 0usize;
        if mode == LeaseMode::Exclusive {
            let active_locks = {
                let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                cache
                    .inodes
                    .get(&inode)
                    .map(|e| e.local_locks.export_locks())
                    .unwrap_or_default()
            };
            if !active_locks.is_empty() {
                locks_handed_over = active_locks.len();
                let handover_res = self.rpc(VolumeRequest::HandoverLocks {
                    inode,
                    lease_epoch: epoch,
                    locks: active_locks,
                });
                match handover_res {
                    Ok(VolumeResponse::Unit) => {
                        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(entry) = cache.inodes.get_mut(&inode) {
                            entry.local_locks.clear();
                        }
                    }
                    Ok(_) => {
                        self.clear_recalling_flag(inode, epoch);
                        return Err(VolumeClientError::UnexpectedResponse("Unit"));
                    }
                    Err(err) if err.is_stale_lease_epoch() => {
                        let (preserved_dirty_bytes, preserved_dirty_pages) = {
                            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(entry) = cache.inodes.get_mut(&inode) {
                                if entry.lease.is_none_or(|l| l.epoch == epoch) {
                                    entry.mark_lease_revoked_preserve_dirty();
                                }
                                (entry.dirty_bytes(), entry.dirty_pages.len())
                            } else {
                                (0, 0)
                            }
                        };
                        self.session.untrack_file_lease_epoch(inode, epoch);
                        return Ok(FileRecallOutcome::RevokedPreservedDirty {
                            inode,
                            epoch,
                            preserved_dirty_bytes,
                            preserved_dirty_pages,
                        });
                    }
                    Err(err) => {
                        self.clear_recalling_flag(inode, epoch);
                        return Err(err);
                    }
                }
            }
        }

        // Drop local usability for `epoch` before sending `ReleaseLease`; if the reply is
        // unconfirmed, a pending release is queued for retry on subsequent polls / acquires.
        match self.release_file_lease_epoch(inode, epoch)? {
            ReleaseOutcome::Released => Ok(FileRecallOutcome::Released {
                inode,
                epoch,
                chunks_published: stats.chunks_published,
                bytes_published: stats.bytes_published,
                progress_reports_sent: stats.progress_reports_sent,
                locks_handed_over,
                shared_mmap_revoked,
            }),
            ReleaseOutcome::StaleEpoch => {
                let (preserved_dirty_bytes, preserved_dirty_pages) = {
                    let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = cache.inodes.get_mut(&inode) {
                        if entry.lease.is_none_or(|l| l.epoch == epoch) {
                            entry.mark_lease_revoked_preserve_dirty();
                        }
                        (entry.dirty_bytes(), entry.dirty_pages.len())
                    } else {
                        (0, 0)
                    }
                };
                Ok(FileRecallOutcome::RevokedPreservedDirty {
                    inode,
                    epoch,
                    preserved_dirty_bytes,
                    preserved_dirty_pages,
                })
            }
        }
    }

    pub(super) fn give_up_file_recall(
        &self,
        inode: InodeId,
        epoch: LeaseEpoch,
        _guard: &ActiveRecallGuard<'_>,
    ) -> Result<FileRecallOutcome, VolumeClientError> {
        let release_res = self.release_file_lease_epoch(inode, epoch);
        let (preserved_dirty_bytes, preserved_dirty_pages) = {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.inodes.get_mut(&inode) {
                if entry.lease.is_none_or(|l| l.epoch == epoch) {
                    entry.mark_lease_revoked_preserve_dirty();
                }
                (entry.dirty_bytes(), entry.dirty_pages.len())
            } else {
                (0, 0)
            }
        };
        let _ = release_res?;
        Ok(FileRecallOutcome::RevokedPreservedDirty {
            inode,
            epoch,
            preserved_dirty_bytes,
            preserved_dirty_pages,
        })
    }

    /// Returns `true` if this mount holds, is acquiring, or may still be considered by the
    /// service to hold any file lease (any mode, including recalling) or directory lease.
    pub fn may_hold_any_lease(&self) -> bool {
        // Keep polling while: an in-flight acquire, active recall, deferred notice, or possible
        // orphan may match a lease the service holds (checked before the stores so a completed
        // acquire is visible below); a pending release still needs confirmation; the session holds
        // or has an unacked lease RPC; or `dir_leases`/`cache` holds a live or recalling local lease.
        {
            let rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
            if !rs.in_flight_acquires.is_empty()
                || !rs.active_recalls.is_empty()
                || !rs.waiting_recalls.is_empty()
                || !rs.pending_releases.is_empty()
                || !rs.deferred_recalls.is_empty()
                || !rs.possible_orphans.is_empty()
            {
                return true;
            }
        }
        if self.session.has_held_or_pending_lease() {
            return true;
        }
        if self.dir_leases.has_any_lease() {
            return true;
        }
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.inodes.values().any(|e| e.lease.is_some())
    }

    /// Drain pushed recall notices from the transport and optionally poll the service for
    /// pending recalls, retrying any unconfirmed releases first and executing each recall
    /// handler in order.
    ///
    /// Every stage runs on every call (pending release retries, deferred and pushed notices,
    /// `PollRecalls` when `poll_service && may_hold_any_lease()`, and newly polled notices),
    /// returning the first error recorded across any stage at the end so one failing recall
    /// cannot starve healthy recalls.
    ///
    /// When `poll_service` is `true` and this mount has no pending releases, no deferred
    /// notices, no in-flight acquires, no active recalls, no possible orphans from uncertain
    /// acquires, and no held file or directory leases, returns without sending a `PollRecalls`
    /// RPC after still draining any transport-pushed notices.
    pub fn poll_and_handle_recalls(
        &self,
        poll_service: bool,
    ) -> Result<Vec<RecallOutcome>, VolumeClientError> {
        let mut first_err: Option<VolumeClientError> = None;

        if poll_service {
            let pending: Vec<PendingRelease> = {
                let rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
                rs.pending_releases.iter().copied().collect()
            };
            for item in pending {
                if let Err(err) = self.send_pending_release(item)
                    && first_err.is_none()
                {
                    first_err = Some(err);
                }
            }
        }

        let mut outcomes = Vec::new();
        let pushed_notices = match self.session.drain_transport_recalls() {
            Ok(pushed) => pushed,
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(err);
                }
                Vec::new()
            }
        };
        let mut initial_notices = {
            let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut rs.deferred_recalls)
        };
        initial_notices.extend(pushed_notices);
        if let Err(err) = self.process_recall_notices(initial_notices, &mut outcomes)
            && first_err.is_none()
        {
            first_err = Some(err);
        }

        if poll_service && self.may_hold_any_lease() {
            match self.rpc(VolumeRequest::PollRecalls {
                volume_id: self.config.volume_id,
                job_id: self.config.job_id,
            }) {
                Ok(VolumeResponse::Recalls { notices }) => {
                    if let Err(err) = self.process_recall_notices(notices, &mut outcomes)
                        && first_err.is_none()
                    {
                        first_err = Some(err);
                    }
                }
                Ok(_) => {
                    if first_err.is_none() {
                        first_err = Some(VolumeClientError::UnexpectedResponse("Recalls"));
                    }
                }
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(outcomes)
    }

    /// Long-poll for pending file or directory lease recalls up to `timeout` and handle them
    /// immediately (`#1465`).
    ///
    /// - When this mount holds **no** leases (and has no in-flight acquires, pending releases,
    ///   or deferred recalls), parks locally on `lease_acquired_cv` up to `timeout` with
    ///   **ZERO** service/relay RPCs, waking immediately on [`Self::wake_recall_waiter`] or
    ///   when this mount acquires a lease.
    /// - When this mount may hold a lease, issues a single bounded `WaitRecalls` RPC
    ///   (capped at [`MAX_WAIT_RECALLS_TIMEOUT_MS`]) that returns in `< 1 ms` as soon as any
    ///   recall is enqueued for this mount.
    pub fn wait_and_handle_recalls(
        &self,
        timeout: Duration,
    ) -> Result<Vec<RecallOutcome>, VolumeClientError> {
        let deadline = Instant::now() + timeout;

        // First flush any pending releases and handle any locally deferred or transport-pushed notices.
        let mut first_err: Option<VolumeClientError> = None;
        let pending: Vec<PendingRelease> = {
            let rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
            rs.pending_releases.iter().copied().collect()
        };
        for item in pending {
            if let Err(err) = self.send_pending_release(item)
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }

        let mut outcomes = Vec::new();
        let pushed_notices = match self.session.drain_transport_recalls() {
            Ok(pushed) => pushed,
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(err);
                }
                Vec::new()
            }
        };
        let mut initial_notices = {
            let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut rs.deferred_recalls)
        };
        initial_notices.extend(pushed_notices);
        if !initial_notices.is_empty()
            && let Err(err) = self.process_recall_notices(initial_notices, &mut outcomes)
            && first_err.is_none()
        {
            first_err = Some(err);
        }
        if !outcomes.is_empty() {
            if let Some(err) = first_err {
                return Err(err);
            }
            return Ok(outcomes);
        }
        if let Some(err) = first_err {
            return Err(err);
        }

        // If this mount holds no leases at all, wait locally on `lease_acquired_cv` with ZERO
        // service RPCs until either a lease is acquired, `wake_recall_waiter()` is called, or
        // `timeout` expires.
        if !self.may_hold_any_lease() {
            let observed_gen = *self
                .lease_wait_gen
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !self.may_hold_any_lease() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(Vec::new());
                }
                let gen_guard = self
                    .lease_wait_gen
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if *gen_guard == observed_gen {
                    let (_guard, _) = self
                        .lease_acquired_cv
                        .wait_timeout(gen_guard, remaining)
                        .unwrap_or_else(|e| e.into_inner());
                }
            }
            if !self.may_hold_any_lease() {
                return Ok(Vec::new());
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout_ms = u32::try_from(remaining.as_millis())
            .unwrap_or(u32::MAX)
            .min(MAX_WAIT_RECALLS_TIMEOUT_MS);
        let notices = self.session.wait_recalls(timeout_ms)?;
        if !notices.is_empty() {
            self.process_recall_notices(notices, &mut outcomes)?;
        }
        Ok(outcomes)
    }

    pub(super) fn process_recall_notices(
        &self,
        notices: Vec<RecallNotice>,
        outcomes: &mut Vec<RecallOutcome>,
    ) -> Result<(), VolumeClientError> {
        let mut first_err: Option<VolumeClientError> = None;

        for notice in notices {
            let target = match notice {
                RecallNotice::FileRecall { inode, .. } => LeaseTarget::File(inode),
                RecallNotice::DirRecall { dir_inode, .. } => LeaseTarget::Dir(dir_inode),
            };
            let Some(recall_guard) = ActiveRecallGuard::try_enter_or_defer(
                &self.recall_state,
                &self.recall_done_cv,
                target,
                notice.clone(),
            ) else {
                continue;
            };

            let pending_key = recall_notice_key(&notice);
            let res = match notice {
                RecallNotice::FileRecall { inode, epoch, .. } => self
                    .handle_file_recall_inner(inode, epoch, &recall_guard)
                    .map(RecallOutcome::File),
                RecallNotice::DirRecall {
                    dir_inode, epoch, ..
                } => self
                    .handle_dir_recall_inner(dir_inode, epoch, &recall_guard)
                    .map(RecallOutcome::Dir),
            };
            match res {
                Ok(outcome) => {
                    {
                        let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
                        rs.recall_failures.remove(&pending_key);
                    }
                    outcomes.push(outcome);
                }
                Err(err) => {
                    let should_give_up = {
                        let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
                        let retryable = !matches!(err, VolumeClientError::SharedMmapRefused)
                            && !rs.pending_releases.contains(&pending_key);
                        if !retryable {
                            rs.recall_failures.remove(&pending_key);
                            false
                        } else {
                            let attempts = rs.recall_failures.entry(pending_key).or_insert(0);
                            *attempts = attempts.saturating_add(1);
                            if *attempts >= self.config.recall_retry_limit {
                                rs.recall_failures.remove(&pending_key);
                                true
                            } else {
                                rs.push_deferred_recall(notice.clone());
                                false
                            }
                        }
                    };

                    if should_give_up {
                        let give_up_res = match notice {
                            RecallNotice::FileRecall { inode, epoch, .. } => self
                                .give_up_file_recall(inode, epoch, &recall_guard)
                                .map(RecallOutcome::File),
                            RecallNotice::DirRecall {
                                dir_inode, epoch, ..
                            } => self
                                .give_up_dir_recall(dir_inode, epoch, &recall_guard)
                                .map(RecallOutcome::Dir),
                        };
                        match give_up_res {
                            Ok(outcome) => outcomes.push(outcome),
                            Err(release_err) => {
                                if first_err.is_none() {
                                    first_err = Some(release_err);
                                }
                            }
                        }
                    } else if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
            drop(recall_guard);
            if let LeaseTarget::File(inode) = target {
                let _ = self.maybe_release_idle_lease(inode);
            }
        }

        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }
}
