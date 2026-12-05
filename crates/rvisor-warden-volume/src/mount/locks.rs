use crate::cache::InodeCacheEntry;
use crate::error::VolumeClientError;
use crate::proto::{
    ByteRangeLock, InodeId, LockKind, LockOwner, LockResult, VolumeRequest, VolumeResponse,
};
use crate::transport::{BlobReader, BlobUploader, VolumeTransport};

use super::SharedVolumeMount;
use super::recall_state::LeaseTarget;

impl<T: VolumeTransport, U: BlobUploader, R: BlobReader> SharedVolumeMount<T, U, R> {
    // -----------------------------------------------------------------------
    // Advisory byte-range locks (`B:F14.1`, `B:F14.2`, `B:F14.5`)
    // -----------------------------------------------------------------------

    /// Acquire or modify an advisory byte-range lock on `inode` for opaque `owner`.
    ///
    /// - Under an active `Exclusive` lease: executes 100% locally with ZERO service RPCs.
    /// - Otherwise: issues a service `Lock` RPC and revalidates cached metadata & extent
    ///   versions on acquisition.
    pub fn lock(
        &self,
        inode: InodeId,
        owner: LockOwner,
        kind: LockKind,
        start: u64,
        len: u64,
    ) -> Result<LockResult, VolumeClientError> {
        if kind == LockKind::Unlock {
            self.unlock(inode, owner, start, len)?;
            return Ok(LockResult::Acquired);
        }

        // Fast path: 100% local under Exclusive lease (zero RPCs).
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.inodes.get_mut(&inode)
                && entry.has_active_exclusive_lease()
            {
                return Ok(entry.local_locks.lock(owner, kind, start, len));
            }
        }

        // Service-mediated lock path (SharedWrite or unleased).
        let resp = self.rpc(VolumeRequest::Lock {
            inode,
            owner,
            kind,
            start,
            len,
        })?;
        let (result, revalidated_size, extent_versions, extent_versions_truncated) = match resp {
            VolumeResponse::Lock {
                result,
                revalidated_size,
                extent_versions,
                extent_versions_truncated,
            } => (
                result,
                revalidated_size,
                extent_versions,
                extent_versions_truncated,
            ),
            _ => return Err(VolumeClientError::UnexpectedResponse("Lock")),
        };

        if result == LockResult::Acquired {
            let needs_refresh = if extent_versions_truncated {
                true
            } else {
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                match cache.inodes.get_mut(&inode) {
                    Some(entry) => entry.revalidate_versions(revalidated_size, &extent_versions),
                    None => true,
                }
            };
            if needs_refresh {
                let (attr, extents) = self.fetch_getattr(inode)?;
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                cache
                    .inodes
                    .entry(inode)
                    .and_modify(|e| e.apply_revalidated(attr.clone(), extents.clone()))
                    .or_insert_with(|| InodeCacheEntry::new(attr, extents));
            }
        }

        Ok(result)
    }

    /// Release an advisory byte-range lock on `inode` for opaque `owner`.
    ///
    /// - Under an active `Exclusive` lease: executes 100% locally with ZERO service RPCs
    ///   (matching local-FS SQLite throughput; any subsequent contender triggers a recall that
    ///   publishes all dirty extents and hands over active locks before releasing the lease).
    /// - Under `SharedWrite` or non-exclusive access (`B:F14.1`): **ALWAYS publishes all
    ///   dirty extents for `inode` BEFORE sending `Unlock` to the service**, regardless of
    ///   [`VolumeFsyncMode`] (`RemoteDurable` or `LocalOnly`).
    pub fn unlock(
        &self,
        inode: InodeId,
        owner: LockOwner,
        start: u64,
        len: u64,
    ) -> Result<(), VolumeClientError> {
        let mut handled_locally = false;
        let mut became_idle = false;
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.inodes.get_mut(&inode) {
                if entry.has_active_exclusive_lease() {
                    entry.local_locks.unlock(owner, start, len);
                    handled_locally = true;
                    became_idle = entry.open_write_handles == 0
                        && entry.writable_shared_mmaps == 0
                        && entry.local_locks.is_empty()
                        && !entry.needs_publish();
                } else {
                    // Clear any local lock record when a recall is in flight (`recalling == true`)
                    // or the lease transitioned while we still send `Lock(Unlock)` to the service.
                    entry.local_locks.unlock(owner, start, len);
                }
            }
        }
        if handled_locally {
            if became_idle {
                self.maybe_release_idle_lease(inode)?;
            }
            return Ok(());
        }

        // Wait for any active recall on `inode` (which may have an in-flight `HandoverLocks`
        // RPC) to finish before publishing or sending `Lock(Unlock)`. Without this wait,
        // `Lock(Unlock)` could reach the service BEFORE `HandoverLocks`, becoming a no-op
        // while `HandoverLocks` then installs the unlocked range at the service forever.
        // Lock ordering: `cache` is NOT held while waiting on `recall_state`.
        {
            let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
            while rs.has_conflicting_active_recall(LeaseTarget::File(inode)) {
                rs = self
                    .recall_done_cv
                    .wait(rs)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }

        // If the recall aborted before releasing the exclusive lease (e.g., transient error
        // restored `recalling = false`), our local unlock above already removed the lock.
        let mut recovered_locally = false;
        let mut recovered_idle = false;
        {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.inodes.get(&inode)
                && entry.has_active_exclusive_lease()
            {
                recovered_locally = true;
                recovered_idle = entry.open_write_handles == 0
                    && entry.writable_shared_mmaps == 0
                    && entry.local_locks.is_empty()
                    && !entry.needs_publish();
            }
        }
        if recovered_locally {
            if recovered_idle {
                self.maybe_release_idle_lease(inode)?;
            }
            return Ok(());
        }

        // Non-exclusive unlock (`B:F14.1`): ALWAYS publish dirty data BEFORE unlocking,
        // even under `VolumeFsyncMode::LocalOnly`!
        let has_unpublished = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache
                .inodes
                .get(&inode)
                .is_some_and(InodeCacheEntry::needs_publish)
        };
        if has_unpublished {
            let _ = self.publish_inode_internal(inode, usize::MAX, false)?;
        }

        let resp = self.rpc(VolumeRequest::Lock {
            inode,
            owner,
            kind: LockKind::Unlock,
            start,
            len,
        })?;
        match resp {
            VolumeResponse::Lock { .. } => {
                let _ = self.maybe_release_idle_lease(inode);
                Ok(())
            }
            _ => Err(VolumeClientError::UnexpectedResponse("Lock")),
        }
    }

    /// Query whether acquiring `(owner, kind, start, len)` on `inode` would conflict with
    /// another owner's advisory byte-range lock.
    ///
    /// - Under an active `Exclusive` lease: checks the local lock table with zero RPCs.
    /// - Otherwise: probes the volume service and releases the probe lock if uncontended.
    pub fn query_lock(
        &self,
        inode: InodeId,
        owner: LockOwner,
        kind: LockKind,
        start: u64,
        len: u64,
    ) -> Result<Option<ByteRangeLock>, VolumeClientError> {
        if kind == LockKind::Unlock {
            return Ok(None);
        }

        // Fast path: 100% local under active Exclusive lease.
        {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.inodes.get(&inode)
                && entry.has_active_exclusive_lease()
            {
                return Ok(entry.local_locks.query_conflict(owner, kind, start, len));
            }
        }

        // Service-mediated conflict probe.
        let resp = self.rpc(VolumeRequest::Lock {
            inode,
            owner,
            kind,
            start,
            len,
        })?;
        match resp {
            VolumeResponse::Lock {
                result: LockResult::Contended,
                ..
            } => Ok(Some(ByteRangeLock {
                owner: 0,
                kind: LockKind::Exclusive,
                start,
                len,
            })),
            VolumeResponse::Lock {
                result: LockResult::Acquired,
                ..
            } => {
                let _ = self.rpc(VolumeRequest::Lock {
                    inode,
                    owner,
                    kind: LockKind::Unlock,
                    start,
                    len,
                });
                Ok(None)
            }
            _ => Err(VolumeClientError::UnexpectedResponse("Lock")),
        }
    }

    /// Release every advisory byte-range lock held by `owner` on `inode` (e.g., on POSIX
    /// `close(2)` cleanup), flushing dirty data first when non-exclusive.
    pub fn release_owner_locks(
        &self,
        inode: InodeId,
        owner: LockOwner,
    ) -> Result<(), VolumeClientError> {
        self.unlock(inode, owner, 0, 0)
    }
}
