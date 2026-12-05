use std::collections::HashSet;

use crate::cache::{CommittedExtent, DirtyPageSnapshot, InodeCacheEntry};
use crate::dir_lease::{LocalLookupResult, LocalMutationOutcome, LocalUnlinkOutcome, NewEntry};
use crate::error::VolumeClientError;
use crate::proto::{
    DirBatchOp, DirEntry, DirLeaseEpoch, ExtentDelta, FileKind, InodeAttr, InodeId,
    VolumeFsyncMode, VolumeRequest, VolumeResponse,
};
use crate::recall::{DirRecallOutcome, RecallOutcome};
use crate::transport::{BlobReader, BlobUploader, VolumeTransport};

use super::publish::{build_committed_extents, is_transport_wide_failure};
use super::recall_state::{
    ActiveRecallGuard, InFlightAcquireGuard, LeaseTarget, PendingRelease, ReleaseOutcome,
};
use super::{SharedVolumeMount, now_unix_ms};

struct UploadedBatchFile {
    inode: InodeId,
    committed: Vec<CommittedExtent>,
    new_size: u64,
    mtime_unix_ms: u64,
    /// `true` when `CreateFile` created the inode empty (`extents = []`, `size = 0`) because its
    /// coalesced extent list exceeded one `PublishDirBatch` frame, so all dirty pages (and any
    /// trailing size extension) must be published via continuation `Publish` RPCs immediately
    /// after `PublishDirBatch` commits.
    split: bool,
}

impl<T: VolumeTransport, U: BlobUploader, R: BlobReader> SharedVolumeMount<T, U, R> {
    // -----------------------------------------------------------------------
    // Namespace operations & Directory leases (B:F15.2)
    // -----------------------------------------------------------------------

    /// Acquire a directory lease on `dir_inode` carrying a reserved inode range.
    ///
    /// If `dir_inode` (or an ancestor directory covering it) is already leased, returns its
    /// existing epoch with zero RPCs.
    pub fn acquire_dir_lease(
        &self,
        dir_inode: InodeId,
    ) -> Result<DirLeaseEpoch, VolumeClientError> {
        self.ensure_writable()?;
        let _acquire_guard = InFlightAcquireGuard::try_enter(
            &self.recall_state,
            LeaseTarget::Dir(dir_inode),
            self.config.job_id,
        )?;
        if let Some(epoch) = self.dir_leases.lease_epoch_for_dir(dir_inode) {
            return Ok(epoch);
        }

        let target = LeaseTarget::Dir(dir_inode);
        self.flush_pending_releases_for_target(target)?;

        let observed_seq = self.orphan_seq();
        let (raw_res, dropped_after_disconnect) =
            self.rpc_reporting_disconnect(VolumeRequest::AcquireDirLease {
                dir_inode,
                reserved_ino_count: self.config.dir_lease.reserved_ino_count,
            });
        let res = match raw_res {
            Ok(VolumeResponse::DirLeaseGranted {
                epoch,
                ino_start,
                ino_count,
                ownership,
            }) => Ok((epoch, ino_start, ino_count, ownership)),
            Ok(VolumeResponse::DirLeasePendingRecall { holder_job_id }) => {
                Err(VolumeClientError::DirLeasePendingRecall {
                    dir_inode,
                    holder_job_id,
                })
            }
            Ok(_) => Err(VolumeClientError::UnexpectedResponse("DirLeaseGranted")),
            Err(err) => Err(err),
        };

        match res {
            Ok((epoch, ino_start, ino_count, ownership)) => {
                self.dir_leases
                    .install_lease(dir_inode, epoch, ino_start, ino_count, ownership);
                self.session.track_dir_lease(dir_inode, epoch);
                self.clear_possible_orphan_on_acquire(target, observed_seq);
                self.notify_lease_waiter();
                Ok(epoch)
            }
            Err(err) => {
                if dropped_after_disconnect || err.acquire_may_have_been_applied() {
                    self.record_possible_orphan(target);
                }
                Err(err)
            }
        }
    }

    /// Look up `name` inside `parent`, consulting the local directory-lease overlay first.
    pub fn lookup(&self, parent: InodeId, name: &str) -> Result<InodeAttr, VolumeClientError> {
        match self.dir_leases.lookup_local(parent, name) {
            LocalLookupResult::Hit(mut attr) => {
                let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = cache.inodes.get(&attr.inode) {
                    attr = entry.attr.clone();
                    attr.size = entry.local_size;
                    if let Some(mtime) = entry.dirty_mtime_unix_ms {
                        attr.mtime_unix_ms = mtime;
                    }
                }
                return Ok(attr);
            }
            LocalLookupResult::Tombstoned | LocalLookupResult::UnpublishedParentMiss => {
                return Err(VolumeClientError::NotFound(format!("{parent}/{name}")));
            }
            LocalLookupResult::Miss => {}
        }

        let sampled_flush_gen = self.dir_leases.current_flush_gen();
        let resp = self.rpc(VolumeRequest::Lookup {
            parent,
            name: name.to_owned(),
        })?;
        match resp {
            VolumeResponse::Attr { attr } => {
                self.update_cached_attr_only(&attr);
                self.dir_leases
                    .refresh_local_dir_attr(parent, name, &attr, sampled_flush_gen);
                Ok(attr)
            }
            _ => Err(VolumeClientError::UnexpectedResponse("Attr")),
        }
    }

    /// List entries of `dir`, serving purely locally for unpublished nested directories and
    /// merging local directory-lease overlays on top of service results otherwise.
    pub fn readdir(&self, dir: InodeId) -> Result<Vec<DirEntry>, VolumeClientError> {
        if let Some(local) = self.dir_leases.readdir_if_unpublished(dir) {
            return Ok(local);
        }

        let resp = self.rpc(VolumeRequest::Readdir { dir })?;
        match resp {
            VolumeResponse::Readdir { entries } => Ok(self.dir_leases.merge_readdir(dir, entries)),
            _ => Err(VolumeClientError::UnexpectedResponse("Readdir")),
        }
    }

    /// Retrieve inode attributes, serving locally when holding an exclusive lease or for
    /// locally created unpublished files, and revalidating from the service otherwise.
    pub fn getattr(&self, inode: InodeId) -> Result<InodeAttr, VolumeClientError> {
        let unpublished_dir = self.dir_leases.is_unpublished_dir(inode);
        {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.inodes.get(&inode)
                && !(entry.unlinked && entry.is_unreferenced())
                && (unpublished_dir
                    || entry.has_active_exclusive_lease()
                    || entry.created_under_dir_lease.is_some())
            {
                let mut attr = entry.attr.clone();
                attr.size = entry.local_size;
                if let Some(mtime) = entry.dirty_mtime_unix_ms {
                    attr.mtime_unix_ms = mtime;
                }
                return Ok(attr);
            }
        }

        let (attr, extents) = self.fetch_getattr(inode)?;
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let entry = cache
            .inodes
            .entry(inode)
            .and_modify(|e| e.apply_revalidated(attr.clone(), extents.clone()))
            .or_insert_with(|| InodeCacheEntry::new(attr, extents));
        let mut effective = entry.attr.clone();
        effective.size = entry.local_size;
        if let Some(mtime) = entry.dirty_mtime_unix_ms {
            effective.mtime_unix_ms = mtime;
        }
        Ok(effective)
    }

    /// Return the cached [`InodeAttr`] for `inode` (reflecting local dirty size and mtime)
    /// without issuing any volume RPC, or `None` if `inode` is not currently cached.
    pub fn cached_attr(&self, inode: InodeId) -> Option<InodeAttr> {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.inodes.get(&inode).map(|entry| {
            let mut attr = entry.attr.clone();
            attr.size = entry.local_size;
            if let Some(mtime) = entry.dirty_mtime_unix_ms {
                attr.mtime_unix_ms = mtime;
            }
            attr
        })
    }

    /// Update inode attributes on the volume service (flushing parent batch first if needed).
    #[allow(clippy::too_many_arguments)]
    pub fn setattr(
        &self,
        inode: InodeId,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        mtime_unix_ms: Option<u64>,
        atime_unix_ms: Option<u64>,
    ) -> Result<InodeAttr, VolumeClientError> {
        self.ensure_writable()?;
        if let Some(root) = self.dir_leases.unpublished_file_root(inode) {
            self.flush_dir_batch(root)?;
        }
        let sampled_flush_gen = self.dir_leases.current_flush_gen();
        let resp = self.rpc(VolumeRequest::Setattr {
            inode,
            mode,
            uid,
            gid,
            size,
            mtime_unix_ms,
            atime_unix_ms,
        })?;
        match resp {
            VolumeResponse::Attr { attr } => {
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = cache.inodes.get_mut(&inode) {
                    if let Some(new_size) = size {
                        entry.truncate_local(new_size);
                        entry.unpublished_size = false;
                        entry.pending_trailing_truncate = false;
                    } else if !entry.has_unpublished_state() {
                        entry.local_size = attr.size;
                    }
                    entry.attr = attr.clone();
                }
                drop(cache);
                self.dir_leases
                    .refresh_local_attr_by_inode(&attr, sampled_flush_gen);
                Ok(attr)
            }
            _ => Err(VolumeClientError::UnexpectedResponse("Attr")),
        }
    }

    /// Create a regular file inside `parent`.
    ///
    /// When `parent` is covered by an active directory lease (including nested subdirectories
    /// created locally under a leased directory), allocates an inode from the reserved range
    /// and queues the creation locally with ZERO RPCs (flushing automatically only when
    /// `max_batch_ops`, `max_batch_age`, or the reserved inode range is reached).
    pub fn create(
        &self,
        parent: InodeId,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<InodeAttr, VolumeClientError> {
        self.create_entry(parent, name, mode, uid, gid, NewEntry::File)
    }

    /// Create a symlink with opaque pathname bytes under the parent directory lease.
    pub fn symlink(
        &self,
        parent: InodeId,
        name: &str,
        target: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<InodeAttr, VolumeClientError> {
        if !crate::proto::valid_symlink_target(target) {
            return Err(VolumeClientError::InvalidArgument(
                "invalid symlink target".into(),
            ));
        }
        self.create_entry(parent, name, mode, uid, gid, NewEntry::Symlink(target))
    }

    /// Create a directory inside `parent`.
    ///
    /// Under an active directory lease, executes locally with ZERO RPCs and automatically
    /// covers the new nested directory under the parent lease (`B:F15.2`).
    pub fn mkdir(
        &self,
        parent: InodeId,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<InodeAttr, VolumeClientError> {
        self.create_entry(parent, name, mode, uid, gid, NewEntry::Directory)
    }

    pub(super) fn create_entry(
        &self,
        parent: InodeId,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
        kind: NewEntry<'_>,
    ) -> Result<InodeAttr, VolumeClientError> {
        self.ensure_writable()?;
        let now_ms = now_unix_ms();
        let mut absent_at_epoch = None;
        loop {
            let local = self.dir_leases.try_create_entry(
                parent,
                name,
                mode,
                uid,
                gid,
                now_ms,
                kind,
                absent_at_epoch,
                |attr, root_dir| {
                    #[cfg(test)]
                    if let Some(hook) = self.before_cache_insert.lock().unwrap().take() {
                        hook();
                    }
                    let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    let mut entry = InodeCacheEntry::new(attr.clone(), Vec::new());
                    if attr.kind != FileKind::Directory {
                        entry.created_under_dir_lease = Some(root_dir);
                    }
                    cache.inodes.insert(attr.inode, entry);
                },
            );
            match local {
                LocalMutationOutcome::Done {
                    attr,
                    root_dir,
                    hit_batch_cap,
                } => {
                    if hit_batch_cap {
                        self.flush_dir_batch(root_dir)?;
                    }
                    return Ok(attr);
                }
                LocalMutationOutcome::Draining { root_dir } => {
                    return Err(VolumeClientError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: self.config.job_id,
                    });
                }
                LocalMutationOutcome::NeedsFlush { root_dir } => {
                    self.flush_dir_batch(root_dir)?;
                }
                LocalMutationOutcome::NeedsInodeReplenish { root_dir, epoch } => {
                    self.replenish_dir_lease(root_dir, epoch, parent)?;
                }
                LocalMutationOutcome::CheckName { epoch } => match self.lookup(parent, name) {
                    Ok(_) => {
                        return Err(VolumeClientError::AlreadyExists(format!("{parent}/{name}")));
                    }
                    Err(VolumeClientError::NotFound(_)) => absent_at_epoch = Some(epoch),
                    Err(err) => return Err(err),
                },
                LocalMutationOutcome::Err(err) => return Err(err),
                LocalMutationOutcome::NotLeased => break,
            }
        }

        let resp = self.rpc(match kind {
            NewEntry::Symlink(target) => VolumeRequest::Symlink {
                parent,
                name: name.to_owned(),
                target: target.to_vec(),
                mode,
                uid,
                gid,
            },
            NewEntry::Directory => VolumeRequest::Mkdir {
                parent,
                name: name.to_owned(),
                mode,
                uid,
                gid,
            },
            NewEntry::File => VolumeRequest::Create {
                parent,
                name: name.to_owned(),
                mode,
                uid,
                gid,
                exclusive: true,
            },
        })?;
        match resp {
            VolumeResponse::Attr { attr } => {
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                cache
                    .inodes
                    .insert(attr.inode, InodeCacheEntry::new(attr.clone(), Vec::new()));
                Ok(attr)
            }
            _ => Err(VolumeClientError::UnexpectedResponse("Attr")),
        }
    }

    /// Remove a file or empty directory from `parent`.
    ///
    /// Executes locally with ZERO RPCs when `parent` is covered by an active directory lease.
    pub fn unlink(
        &self,
        parent: InodeId,
        name: &str,
        is_dir: bool,
    ) -> Result<(), VolumeClientError> {
        self.ensure_writable()?;
        loop {
            match self.dir_leases.try_unlink_local(parent, name, is_dir) {
                LocalUnlinkOutcome::Done {
                    root_dir,
                    unlinked_local_inode,
                    hit_batch_cap,
                } => {
                    if let Some(ino) = unlinked_local_inode {
                        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(entry) = cache.inodes.get_mut(&ino) {
                            let was_unpublished = entry.created_under_dir_lease.is_some();
                            entry.created_under_dir_lease = None;
                            entry.unlinked = true;
                            entry.drop_unreferenced_unlinked_dirty();
                            if entry.is_unreferenced() && (was_unpublished || entry.lease.is_none())
                            {
                                cache.inodes.remove(&ino);
                            }
                        }
                    }
                    if hit_batch_cap {
                        self.flush_dir_batch(root_dir)?;
                    }
                    return Ok(());
                }
                LocalUnlinkOutcome::Draining { root_dir } => {
                    return Err(VolumeClientError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: self.config.job_id,
                    });
                }
                LocalUnlinkOutcome::NeedsFlush { root_dir } => {
                    self.flush_dir_batch(root_dir)?;
                }
                LocalUnlinkOutcome::Err(err) => return Err(err),
                LocalUnlinkOutcome::NotLeased => break,
            }
        }

        let resp = self.rpc(VolumeRequest::Unlink {
            parent,
            name: name.to_owned(),
            is_dir,
        })?;
        match resp {
            VolumeResponse::Unlinked { deleted_inode } => {
                self.evict_deleted_inode(deleted_inode);
                Ok(())
            }
            _ => Err(VolumeClientError::UnexpectedResponse("Unlinked")),
        }
    }

    /// Mark `inode` as unlinked or replaced by a rename issued through this mount.
    ///
    /// Preserves any cached dirty pages so still-open descriptors continue to read them back,
    /// while telling [`Self::sync_mount`] that this inode no longer needs publishing.
    pub fn mark_inode_unlinked(&self, inode: InodeId) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.inodes.get_mut(&inode) {
            entry.unlinked = true;
        }
    }

    /// Atomically rename `(old_parent, old_name)` to `(new_parent, new_name)`.
    ///
    /// Deadlock-free (`B:F15.2`): NEVER holds any local directory mutex across a service RPC.
    /// Flushes any affected leased directory batches independently in canonical ascending
    /// root-inode order, then issues ONE atomic service `Rename` RPC.
    pub fn rename(
        &self,
        old_parent: InodeId,
        old_name: &str,
        new_parent: InodeId,
        new_name: &str,
    ) -> Result<InodeAttr, VolumeClientError> {
        self.ensure_writable()?;
        let roots = self
            .dir_leases
            .affected_roots_sorted(&[old_parent, new_parent]);
        for root in roots {
            self.flush_dir_batch(root)?;
        }

        let resp = self.rpc(VolumeRequest::Rename {
            old_parent,
            old_name: old_name.to_owned(),
            new_parent,
            new_name: new_name.to_owned(),
        })?;
        let (attr, replaced_inode) = match resp {
            VolumeResponse::Renamed {
                attr,
                replaced_inode,
            } => (attr, replaced_inode),
            _ => return Err(VolumeClientError::UnexpectedResponse("Renamed")),
        };

        self.dir_leases
            .record_rename_completed(old_parent, old_name, new_parent, new_name, &attr);
        self.update_cached_attr_only(&attr);
        if let Some(dst_ino) = replaced_inode.filter(|&ino| ino != attr.inode) {
            self.evict_deleted_inode(dst_ino);
        }
        Ok(attr)
    }

    /// Flush all pending batched mutations for the directory lease covering `dir_inode`.
    ///
    /// Never holds any internal mutex across blob upload or `PublishDirBatch` RPCs.
    pub fn flush_dir_batch(&self, dir_inode: InodeId) -> Result<u32, VolumeClientError> {
        let mut total_applied = 0u32;

        let frame_limit = self.session.transport().max_frame_len();
        let default_max_ops = self.config.dir_lease.effective_max_batch_ops();
        let mut max_ops = default_max_ops;
        while let Some(mut batch) = self
            .dir_leases
            .begin_flush_batch_limited(dir_inode, max_ops)
        {
            // Track uploaded dirty pages for locally created files so we promote them to clean
            // extents once `PublishDirBatch` commits.
            let mut uploaded_files: Vec<UploadedBatchFile> = Vec::new();
            let mut retry_max_ops: Option<usize> = None;

            for (op_idx, op) in batch.ops.iter_mut().enumerate() {
                if let DirBatchOp::CreateFile {
                    inode,
                    name,
                    extents,
                    size,
                    mtime_unix_ms,
                    ..
                } = op
                {
                    let fit = match crate::proto::create_file_extent_capacity(name, frame_limit) {
                        Ok(fit) => fit,
                        Err(err) => {
                            if op_idx > 0 {
                                retry_max_ops = Some(op_idx);
                                break;
                            }
                            self.dir_leases
                                .restore_failed_batch(batch.root_dir, batch.ops);
                            return Err(err.into());
                        }
                    };

                    enum BatchCreateAction {
                        Upload {
                            snaps: Vec<DirtyPageSnapshot>,
                            local_size: u64,
                            mtime: u64,
                            split: bool,
                        },
                        ClearUnlinked,
                        Skip,
                    }

                    let action = {
                        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                        match cache.inodes.get_mut(inode) {
                            Some(e) if e.unlinked && e.is_unreferenced() => {
                                BatchCreateAction::ClearUnlinked
                            }
                            Some(e) if e.has_unpublished_state() => {
                                if e.coalesced_dirty_run_count() > fit {
                                    // Coalesced extents exceed one `PublishDirBatch` frame.
                                    // Create the inode empty (`extents = []`, `size = 0`) and
                                    // immediately publish all dirty pages via frame-bounded
                                    // `Publish` RPCs under an ephemeral write lease. Keeping the
                                    // initial creation empty ensures the follow-up `AcquireLease`
                                    // reply carries zero extents and stays well within the pager
                                    // relay reply limit.
                                    BatchCreateAction::Upload {
                                        snaps: Vec::new(),
                                        local_size: e.local_size,
                                        mtime: e.dirty_mtime_unix_ms.unwrap_or(*mtime_unix_ms),
                                        split: true,
                                    }
                                } else {
                                    BatchCreateAction::Upload {
                                        snaps: e.snapshot_dirty_chunk_for_publish(usize::MAX),
                                        local_size: e.local_size,
                                        mtime: e.dirty_mtime_unix_ms.unwrap_or(*mtime_unix_ms),
                                        split: false,
                                    }
                                }
                            }
                            Some(e) if e.unlinked => BatchCreateAction::ClearUnlinked,
                            _ => BatchCreateAction::Skip,
                        }
                    };

                    match action {
                        BatchCreateAction::ClearUnlinked => {
                            extents.clear();
                            *size = 0;
                        }
                        BatchCreateAction::Upload {
                            snaps,
                            local_size,
                            mtime,
                            split,
                        } => {
                            let (deltas, committed, op_size) = if snaps.is_empty() {
                                (Vec::new(), Vec::new(), if split { 0 } else { local_size })
                            } else {
                                match self.upload_dirty_snapshots(&snaps) {
                                    Ok(runs) => {
                                        let deltas: Vec<ExtentDelta> =
                                            runs.iter().map(|r| r.delta.clone()).collect();
                                        let committed =
                                            build_committed_extents(runs, &snaps, |_, _| 1);
                                        (deltas, committed, local_size)
                                    }
                                    Err(err) => {
                                        self.dir_leases
                                            .restore_failed_batch(batch.root_dir, batch.ops);
                                        return Err(err);
                                    }
                                }
                            };
                            *extents = deltas;
                            *size = op_size;
                            *mtime_unix_ms = mtime;
                            uploaded_files.push(UploadedBatchFile {
                                inode: *inode,
                                committed,
                                new_size: op_size,
                                mtime_unix_ms: mtime,
                                split,
                            });
                        }
                        BatchCreateAction::Skip => {}
                    }
                }
            }

            if let Some(next_max) = retry_max_ops {
                max_ops = next_max;
                self.dir_leases
                    .restore_failed_batch(batch.root_dir, batch.ops);
                continue;
            }

            // Include the uploaded extent descriptors in every frame measurement.
            match crate::proto::dir_batch_prefix(&batch.ops, frame_limit) {
                Ok(count) if count < batch.ops.len() => {
                    max_ops = count;
                    self.dir_leases
                        .restore_failed_batch(batch.root_dir, batch.ops);
                    continue;
                }
                Ok(_) => {}
                Err(err) => {
                    self.dir_leases
                        .restore_failed_batch(batch.root_dir, batch.ops);
                    return Err(err.into());
                }
            }
            let rpc_res = self.rpc(VolumeRequest::PublishDirBatch {
                dir_inode: batch.root_dir,
                epoch: batch.epoch,
                ops: batch.ops.clone(),
            });

            match rpc_res {
                Ok(VolumeResponse::PublishDirBatch { applied }) => {
                    let mut split_inodes: Vec<InodeId> = Vec::new();
                    // Clear unpublished markers and promote uploaded dirty pages to clean extents
                    // before removing the files from `dir_leases.unpublished_files` so no waiter
                    // observes `unpublished_file_root == None` while `created_under_dir_lease` or
                    // `unpublished_size` is still set.
                    {
                        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                        for op in &batch.ops {
                            if let DirBatchOp::CreateFile { inode, .. }
                            | DirBatchOp::Symlink { inode, .. } = op
                                && let Some(entry) = cache.inodes.get_mut(inode)
                            {
                                entry.created_under_dir_lease = None;
                                let is_split = uploaded_files
                                    .iter()
                                    .any(|uf| uf.inode == *inode && uf.split);
                                if !is_split {
                                    entry.unpublished_size = false;
                                    entry.pending_trailing_truncate = false;
                                }
                                entry.drop_unreferenced_unlinked_dirty();
                                if !entry.has_unpublished_state() {
                                    entry.dirty_mtime_unix_ms = None;
                                }
                            }
                        }
                        for uf in uploaded_files {
                            if uf.split {
                                split_inodes.push(uf.inode);
                            }
                            if let Some(entry) = cache.inodes.get_mut(&uf.inode) {
                                if uf.split {
                                    entry.attr.size = uf.new_size;
                                    let needs_tail = entry.local_size > uf.new_size;
                                    entry.unpublished_size = needs_tail;
                                    entry.pending_trailing_truncate = needs_tail;
                                }
                                entry.mark_published(uf.committed, uf.new_size, uf.mtime_unix_ms);
                            }
                        }
                    }
                    let affected_dirs = self
                        .dir_leases
                        .complete_flush_batch(batch.root_dir, &batch.ops);
                    // Evict stale cached directory attrs for directories whose children were
                    // mutated in this committed batch (`#2305`) so subsequent `getattr`/`lookup`
                    // refreshes authoritative `nlink` and `mtime` from the service without
                    // overwriting any concurrent `setattr`.
                    if !affected_dirs.is_empty() {
                        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                        for dir_ino in affected_dirs {
                            if cache
                                .inodes
                                .get(&dir_ino)
                                .is_some_and(|e| e.attr.kind == FileKind::Directory)
                            {
                                cache.inodes.remove(&dir_ino);
                            }
                        }
                    }
                    total_applied = total_applied.saturating_add(applied);
                    max_ops = default_max_ops;

                    for split_inode in split_inodes {
                        self.publish_inode_internal(split_inode, usize::MAX, false)?;
                    }
                }
                Ok(_) => {
                    self.dir_leases
                        .restore_failed_batch(batch.root_dir, batch.ops);
                    return Err(VolumeClientError::UnexpectedResponse("PublishDirBatch"));
                }
                Err(err) if err.is_stale_lease_epoch() => {
                    let removed = self
                        .dir_leases
                        .remove_lease_if_epoch(batch.root_dir, batch.epoch);
                    self.session
                        .untrack_dir_lease_epoch(batch.root_dir, batch.epoch);
                    let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    for ino in removed {
                        if let Some(entry) = cache.inodes.get_mut(&ino) {
                            entry.created_under_dir_lease = None;
                        }
                    }
                    return Err(VolumeClientError::StaleLeaseEpoch {
                        inode: batch.root_dir,
                        expected: None,
                        provided: batch.epoch,
                    });
                }
                Err(err) => {
                    self.dir_leases
                        .restore_failed_batch(batch.root_dir, batch.ops);
                    return Err(err);
                }
            }
        }

        Ok(total_applied)
    }

    /// Flush the full pending batch of `dir_inode` and wait for durability according to
    /// [`VolumeFsyncMode`] (`B:F15.2`).
    pub fn fsync_dir(&self, dir_inode: InodeId) -> Result<u32, VolumeClientError> {
        let applied = self.flush_dir_batch(dir_inode)?;
        if self.config.fsync_mode == VolumeFsyncMode::RemoteDurable {
            self.uploader.sync_durable()?;
        }
        Ok(applied)
    }

    /// Release every directory lease whose pending batch is empty and every file lease whose
    /// inode has no open write handle, no writable shared mapping, no local lock, and nothing
    /// unpublished (also retrying any previously unconfirmed pending releases and dropping dirty
    /// pages of unlinked inodes that no handle or mapping refers to).
    ///
    /// A stale-epoch response counts as released. Stops at the first transport-wide failure and
    /// reports it; on other failures, continues releasing remaining idle leases and reports the
    /// first error. Any unconfirmed release remains recorded in `pending_releases` and is retried
    /// on subsequent calls, recall polls, or acquires. A lease left alone because an acquire or a
    /// recall is in flight for it is not an error.
    pub fn release_idle_leases(&self) -> Result<(), VolumeClientError> {
        // Drop buffered dirty pages of unlinked inodes that already have no handle and no mapping.
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            for entry in cache.inodes.values_mut() {
                entry.drop_unreferenced_unlinked_dirty();
            }
        }

        let mut first_err: Option<VolumeClientError> = None;
        let mut transport_failed = false;

        // Retry any previously unconfirmed pending releases first so they are confirmed rather
        // than forgotten once the local lease entry has already been removed.
        let pending: Vec<PendingRelease> = {
            let rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
            rs.pending_releases.iter().copied().collect()
        };
        for item in pending {
            if let Err(err) = self.send_pending_release(item) {
                let abort = is_transport_wide_failure(&err);
                if first_err.is_none() {
                    first_err = Some(err);
                }
                if abort {
                    transport_failed = true;
                    break;
                }
            }
        }

        // Release every directory lease whose batch is empty.
        if !transport_failed {
            for root_dir in self.dir_leases.empty_batch_lease_roots() {
                if let Err(err) = self.maybe_release_idle_dir_lease(root_dir) {
                    let abort = is_transport_wide_failure(&err);
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    if abort {
                        transport_failed = true;
                        break;
                    }
                }
            }
        }

        // Release every idle file lease.
        if !transport_failed {
            let mut leased_inodes: Vec<InodeId> = {
                let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                cache
                    .inodes
                    .iter()
                    .filter_map(|(&ino, entry)| entry.lease.is_some().then_some(ino))
                    .collect()
            };
            leased_inodes.sort_unstable();
            for inode in leased_inodes {
                if let Err(err) = self.maybe_release_idle_lease(inode) {
                    let abort = is_transport_wide_failure(&err);
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    if abort {
                        break;
                    }
                }
            }
        }

        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }

    /// Publish everything this mount holds unpublished (`sync_mount`) and release every idle
    /// directory and file lease (`release_idle_leases`).
    pub fn flush_all_and_release_idle(&self) -> Result<(), VolumeClientError> {
        let _ = self.sync_mount()?;
        self.release_idle_leases()
    }

    /// Drain already-queued (deferred and transport-pushed) recall notices without polling the
    /// service or retrying unrelated pending releases, reusing [`Self::process_recall_notices`].
    ///
    /// Stops after the first transport-wide failure and re-defers any remaining notices so an
    /// unreachable service pays only one failed attempt and recovery still handles them.
    pub(super) fn drain_local_recalls_for_sync(&self) -> (u32, Option<VolumeClientError>, bool) {
        let mut first_err: Option<VolumeClientError> = None;
        let mut transport_failed = false;
        let pushed_notices = match self.session.drain_transport_recalls() {
            Ok(pushed) => pushed,
            Err(err) => {
                if is_transport_wide_failure(&err) {
                    return (0, Some(err), true);
                }
                first_err = Some(err);
                Vec::new()
            }
        };
        let notices = {
            let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
            for notice in pushed_notices {
                rs.push_deferred_recall(notice);
            }
            std::mem::take(&mut rs.deferred_recalls)
        };

        let mut outcomes = Vec::new();
        let mut iter = notices.into_iter();
        while let Some(notice) = iter.next() {
            if let Err(err) = self.process_recall_notices(vec![notice], &mut outcomes) {
                let abort = is_transport_wide_failure(&err);
                if first_err.is_none() {
                    first_err = Some(err);
                }
                if abort {
                    transport_failed = true;
                    let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
                    for remaining in iter {
                        rs.push_deferred_recall(remaining);
                    }
                    break;
                }
            }
        }

        let ops_flushed = outcomes
            .into_iter()
            .fold(0u32, |acc, outcome| match outcome {
                RecallOutcome::Dir(DirRecallOutcome::Released { ops_flushed, .. }) => {
                    acc.saturating_add(ops_flushed)
                }
                _ => acc,
            });
        (ops_flushed, first_err, transport_failed)
    }

    /// Publish everything this mount still holds unpublished: first handle any already-received
    /// (deferred or transport-pushed) recall notices without polling the service, then flush
    /// every active directory lease's pending batch, then publish every cached inode that still
    /// has dirty data.
    ///
    /// Attempts all pending batches and dirty inodes without holding any internal mutex across
    /// an RPC or blob upload. Returns the total number of applied directory-batch operations if
    /// nothing remains unpublished (and nothing was discarded during this sync), or the first
    /// error annotated with how many dirty inodes or batched operations remain.
    pub fn sync_mount(&self) -> Result<u32, VolumeClientError> {
        let discarded_before = self.dir_leases.discarded_ops_total();
        let (mut total_applied, mut first_err, mut transport_failed) =
            self.drain_local_recalls_for_sync();
        let mut failed_dir_roots: HashSet<InodeId> = HashSet::new();

        if !transport_failed {
            for root_dir in self.dir_leases.pending_batch_roots() {
                match self.flush_dir_batch(root_dir) {
                    Ok(applied) => {
                        total_applied = total_applied.saturating_add(applied);
                    }
                    Err(err) => {
                        failed_dir_roots.insert(root_dir);
                        let abort = is_transport_wide_failure(&err);
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                        if abort {
                            transport_failed = true;
                            break;
                        }
                    }
                }
            }
        }

        if !transport_failed {
            let dirty_inodes: Vec<InodeId> = {
                let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                let mut ids: Vec<InodeId> = cache
                    .inodes
                    .iter()
                    .filter_map(|(&ino, entry)| entry.needs_publish().then_some(ino))
                    .collect();
                ids.sort_unstable();
                ids
            };

            for inode in dirty_inodes {
                if let Some(root_dir) = self.dir_leases.unpublished_file_root(inode)
                    && failed_dir_roots.contains(&root_dir)
                {
                    continue;
                }
                match self.publish_inode_internal(inode, usize::MAX, false) {
                    Ok(_) => {
                        let _ = self.maybe_release_idle_lease(inode);
                    }
                    Err(err) => {
                        let abort = is_transport_wide_failure(&err);
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                        if abort {
                            break;
                        }
                    }
                }
            }
        }

        let remaining_dir_ops = self.dir_leases.total_pending_ops();
        let remaining_dirty_candidates: Vec<InodeId> = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache
                .inodes
                .iter()
                .filter_map(|(&ino, entry)| entry.needs_publish().then_some(ino))
                .collect()
        };
        let remaining_inodes = remaining_dirty_candidates
            .into_iter()
            .filter(|&ino| self.dir_leases.unpublished_file_root(ino).is_none())
            .count();
        let discarded_during_sync = self
            .dir_leases
            .discarded_ops_total()
            .saturating_sub(discarded_before);

        if remaining_inodes > 0 || remaining_dir_ops > 0 || discarded_during_sync > 0 {
            let err = first_err.unwrap_or_else(|| {
                VolumeClientError::InconsistentState("unpublished data remains after sync".into())
            });
            return Err(annotate_sync_mount_error(
                err,
                remaining_inodes,
                remaining_dir_ops,
                discarded_during_sync,
            ));
        }

        if self.config.fsync_mode == VolumeFsyncMode::RemoteDurable {
            self.uploader.sync_durable()?;
        }

        Ok(total_applied)
    }

    /// Return an error describing unpublished data discarded by this mount (for example
    /// pending directory-batch operations dropped after directory lease revocation), if any.
    pub fn discarded_data_error(&self) -> Option<VolumeClientError> {
        self.dir_leases.discarded_error()
    }

    /// Return and clear any recorded error for unpublished data discarded by this mount.
    pub fn take_discarded_data_error(&self) -> Option<VolumeClientError> {
        self.dir_leases.take_discarded_error()
    }

    /// Handle a directory lease recall by flushing all pending ops and releasing the lease.
    pub fn handle_dir_recall(
        &self,
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
    ) -> Result<DirRecallOutcome, VolumeClientError> {
        let guard = ActiveRecallGuard::try_enter(
            &self.recall_state,
            &self.recall_done_cv,
            LeaseTarget::Dir(dir_inode),
            self.config.job_id,
        )?;
        self.handle_dir_recall_inner(dir_inode, epoch, &guard)
    }

    pub(super) fn handle_dir_recall_inner(
        &self,
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
        _guard: &ActiveRecallGuard<'_>,
    ) -> Result<DirRecallOutcome, VolumeClientError> {
        let Some(_drain_guard) = self.dir_leases.begin_drain(dir_inode, epoch) else {
            return match self.release_dir_lease_epoch(dir_inode, epoch)? {
                ReleaseOutcome::Released => Ok(DirRecallOutcome::Released {
                    dir_inode,
                    epoch,
                    ops_flushed: 0,
                }),
                ReleaseOutcome::StaleEpoch => {
                    Ok(DirRecallOutcome::AlreadyReleased { dir_inode, epoch })
                }
            };
        };

        let ops_flushed = match self.flush_dir_batch(dir_inode) {
            Ok(n) => n,
            Err(err) if err.is_stale_lease_epoch() => {
                return Ok(DirRecallOutcome::Revoked { dir_inode, epoch });
            }
            Err(err) => return Err(err),
        };

        match self.release_dir_lease_epoch(dir_inode, epoch)? {
            ReleaseOutcome::Released => Ok(DirRecallOutcome::Released {
                dir_inode,
                epoch,
                ops_flushed,
            }),
            ReleaseOutcome::StaleEpoch => Ok(DirRecallOutcome::Revoked { dir_inode, epoch }),
        }
    }

    pub(super) fn give_up_dir_recall(
        &self,
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
        _guard: &ActiveRecallGuard<'_>,
    ) -> Result<DirRecallOutcome, VolumeClientError> {
        let _ = self.release_dir_lease_epoch(dir_inode, epoch)?;
        Ok(DirRecallOutcome::Revoked { dir_inode, epoch })
    }

    /// Flush, release, and re-acquire a directory lease when its reserved inode range fills up.
    pub(super) fn replenish_dir_lease(
        &self,
        root_dir: InodeId,
        epoch: DirLeaseEpoch,
        target_dir: InodeId,
    ) -> Result<(), VolumeClientError> {
        {
            let Some(_drain_guard) = self.dir_leases.begin_drain(root_dir, epoch) else {
                return Ok(());
            };
            self.flush_dir_batch(root_dir)?;
            let _ = self.release_dir_lease_epoch(root_dir, epoch)?;
        }
        let _ = self.acquire_dir_lease(target_dir)?;
        Ok(())
    }
}

fn format_unpublished_summary(
    remaining_inodes: usize,
    remaining_dir_ops: usize,
    discarded_during_sync: usize,
) -> String {
    let mut parts = Vec::new();
    if remaining_inodes > 0 {
        parts.push(format!(
            "{remaining_inodes} dirty inode(s) still unpublished"
        ));
    }
    if remaining_dir_ops > 0 {
        parts.push(format!(
            "{remaining_dir_ops} batched dir op(s) still unpublished"
        ));
    }
    if discarded_during_sync > 0 {
        parts.push(format!(
            "{discarded_during_sync} batched dir op(s) discarded"
        ));
    }
    parts.join(", ")
}

fn annotate_sync_mount_error(
    first_err: VolumeClientError,
    remaining_inodes: usize,
    remaining_dir_ops: usize,
    discarded_during_sync: usize,
) -> VolumeClientError {
    let summary =
        format_unpublished_summary(remaining_inodes, remaining_dir_ops, discarded_during_sync);
    match first_err {
        VolumeClientError::Disconnected(msg) => {
            VolumeClientError::Disconnected(format!("{summary}: {msg}"))
        }
        VolumeClientError::BlobIo(msg) => VolumeClientError::BlobIo(format!("{summary}: {msg}")),
        VolumeClientError::QuotaExceeded(msg) => {
            VolumeClientError::QuotaExceeded(format!("{summary}: {msg}"))
        }
        VolumeClientError::PermissionDenied(msg) => {
            VolumeClientError::PermissionDenied(format!("{summary}: {msg}"))
        }
        VolumeClientError::InconsistentState(msg) => {
            VolumeClientError::InconsistentState(format!("{summary}: {msg}"))
        }
        VolumeClientError::NotLeader(msg) => {
            VolumeClientError::NotLeader(format!("{summary}: {msg}"))
        }
        VolumeClientError::Ring(msg) => VolumeClientError::Ring(format!("{summary}: {msg}")),
        VolumeClientError::NotFound(msg) => {
            VolumeClientError::NotFound(format!("{summary}: {msg}"))
        }
        VolumeClientError::Remote { code, message } => VolumeClientError::Remote {
            code,
            message: format!("{summary}: {message}"),
        },
        other => VolumeClientError::InconsistentState(format!("{summary}: {other}")),
    }
}
