//! Administrative and maintenance operations: volume creation, snapshots, flush,
//! recall timeout ticks, leader change grace, and bucket import/export.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobSlice, DEFAULT_BLOB_CAP};
use rvisor_protocol::{BlobId, JobId, LeaderTerm};

use super::VolumeService;
use super::apply_ops::validate_import;
use super::command::{
    LogCommand, MaterializedLiveExtent, ResolvedImportFile, read_inode_bytes, validate_name,
};
use super::state::{
    RecallExpiryEntry, RecallExpiryTarget, ServiceState, VolumeState, effective_recall_deadline,
};
use crate::error::VolumeError;
use crate::proto::{
    ExtentBacking, ExtentDelta, ExternalExtentRef, FileKind, ImportedBucketObject, InodeAttr,
    InodeId, ROOT_INODE, RecallReason, SnapshotId, VolumeConfig, VolumeId, VolumeRequest,
    VolumeRequestEnvelope, VolumeResponse,
};
use crate::tree::{TreeInode, VolumeTreeSnapshot};

impl VolumeService {
    pub fn create_volume(
        &self,
        volume_id: VolumeId,
        config: VolumeConfig,
    ) -> Result<(InodeId, BlobId), VolumeError> {
        match self.execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::CreateVolume { volume_id, config },
        })? {
            VolumeResponse::VolumeCreated {
                root_inode,
                root_blob,
                ..
            } => Ok((root_inode, root_blob)),
            other => Err(VolumeError::InvalidArgument(format!(
                "unexpected response to CreateVolume: {other:?}"
            ))),
        }
    }

    /// Process expired file/directory lease recalls at `clock.now_unix_ms()`, revoking any silent
    /// or pause-overrunning holders via replicated log commands.
    pub fn tick_timeouts(&self) -> Result<usize, VolumeError> {
        self.ensure_leader_synced()?;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.check_not_fatal()?;
        let revoked = self.tick_timeouts_locked(&mut guard)?;
        if revoked > 0 {
            self.condvar.notify_all();
        }
        self.check_not_fatal()?;
        Ok(revoked)
    }

    pub(super) fn tick_timeouts_locked(
        &self,
        state: &mut ServiceState,
    ) -> Result<usize, VolumeError> {
        if state.recall_heap.is_empty() && state.pauses.is_empty() {
            return Ok(0);
        }
        let now = self.clock.now_unix_ms();
        if state.pauses.values().any(|p| now >= p.until_unix_ms) {
            self.append_and_apply_locked(
                state,
                LogCommand::PruneExpiredPauses { now_unix_ms: now },
            )?;
        }
        if state.recall_heap.is_empty() {
            return Ok(0);
        }
        if now < state.leader_grace_until_ms {
            return Ok(0);
        }
        if state
            .recall_heap
            .peek()
            .is_none_or(|Reverse(top)| top.deadline_ms > now)
        {
            return Ok(0);
        }

        let mut expired = Vec::new();
        let mut rescheduled = Vec::new();

        while let Some(&Reverse(top)) = state.recall_heap.peek() {
            if top.deadline_ms > now {
                break;
            }
            state.recall_heap.pop();

            let Some(vol) = state.volumes.get(&top.volume_id) else {
                continue;
            };
            match top.target {
                RecallExpiryTarget::File {
                    inode,
                    job_id,
                    epoch,
                } => {
                    let Some(lease) = vol.file_leases.get(&inode).and_then(|m| m.get(&job_id))
                    else {
                        continue;
                    };
                    if lease.epoch != epoch {
                        continue;
                    }
                    let Some(recall) = &lease.recall else {
                        continue;
                    };
                    let deadline = effective_recall_deadline(
                        recall,
                        job_id,
                        &state.pauses,
                        state.leader_grace_until_ms,
                    );
                    if now >= deadline {
                        expired.push(top);
                    } else {
                        rescheduled.push(RecallExpiryEntry {
                            deadline_ms: deadline,
                            ..top
                        });
                    }
                }
                RecallExpiryTarget::Dir { dir_inode, epoch } => {
                    let Some(dl) = vol.dir_leases.get(&dir_inode) else {
                        continue;
                    };
                    if dl.epoch != epoch {
                        continue;
                    }
                    let Some(recall) = &dl.recall else {
                        continue;
                    };
                    let deadline = effective_recall_deadline(
                        recall,
                        dl.job_id,
                        &state.pauses,
                        state.leader_grace_until_ms,
                    );
                    if now >= deadline {
                        expired.push(top);
                    } else {
                        rescheduled.push(RecallExpiryEntry {
                            deadline_ms: deadline,
                            ..top
                        });
                    }
                }
            }
        }

        for entry in rescheduled {
            state.recall_heap.push(Reverse(entry));
        }

        if expired.is_empty() {
            return Ok(0);
        }

        expired.sort_unstable_by_key(|e| match e.target {
            RecallExpiryTarget::File {
                inode,
                job_id,
                epoch,
            } => (
                0u8,
                e.volume_id,
                inode,
                job_id.shard,
                job_id.sequence,
                epoch,
            ),
            RecallExpiryTarget::Dir { dir_inode, epoch } => {
                (1u8, e.volume_id, dir_inode, 0, 0, epoch)
            }
        });

        let mut revoked = 0usize;
        for (idx, entry) in expired.iter().copied().enumerate() {
            let cmd = match entry.target {
                RecallExpiryTarget::File {
                    inode,
                    job_id,
                    epoch,
                } => LogCommand::RevokeFileLease {
                    volume_id: entry.volume_id,
                    inode,
                    job_id,
                    epoch,
                },
                RecallExpiryTarget::Dir { dir_inode, epoch } => LogCommand::RevokeDirLease {
                    volume_id: entry.volume_id,
                    dir_inode,
                    epoch,
                },
            };
            if let Err(err) = self.append_and_apply_locked(state, cmd) {
                for &rem in &expired[idx..] {
                    state.recall_heap.push(Reverse(rem));
                }
                return Err(err);
            }
            revoked += 1;
        }
        Ok(revoked)
    }

    /// Notify the state machine of a consensus leader change, extending all active lease and
    /// recall timers by `config.leader_grace_ms` (`B:F14.5`).
    pub fn on_leader_change(&self) -> Result<LeaderTerm, VolumeError> {
        self.ensure_leader_synced()?;
        let term = self.log.leader_term();
        let grace_until_ms = self
            .clock
            .now_unix_ms()
            .saturating_add(self.config.leader_grace_ms);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.check_not_fatal()?;
        self.append_and_apply_locked(
            &mut guard,
            LogCommand::LeaderChange {
                new_term: term,
                grace_until_ms,
            },
        )?;
        self.check_not_fatal()?;
        Ok(term)
    }

    /// Take a volume snapshot (`quiesce = false`: O(1) fork of committed state; `quiesce = true`:
    /// recalls active leases first and returns [`VolumeError::QuiescePending`] until drained).
    pub fn snapshot_volume(
        &self,
        volume_id: VolumeId,
        quiesce: bool,
    ) -> Result<(SnapshotId, BlobId, u64), VolumeError> {
        match self.execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::SnapshotVolume { volume_id, quiesce },
        })? {
            VolumeResponse::Snapshot {
                snapshot_id,
                root_blob,
                log_index,
            } => Ok((snapshot_id, root_blob, log_index)),
            other => Err(VolumeError::InvalidArgument(format!(
                "unexpected response to SnapshotVolume: {other:?}"
            ))),
        }
    }

    /// Blocking snapshot helper: for `quiesce = true`, issues recalls and waits on the internal
    /// condition variable until all lease holders publish & release (or time out) up to `timeout`.
    pub fn snapshot_volume_wait(
        &self,
        volume_id: VolumeId,
        quiesce: bool,
        timeout: Duration,
    ) -> Result<(SnapshotId, BlobId, u64), VolumeError> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.snapshot_volume(volume_id, quiesce) {
                Ok(res) => return Ok(res),
                Err(VolumeError::QuiescePending { pending_holders }) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(VolumeError::QuiescePending { pending_holders });
                    }
                    let wait_for = (deadline - now).min(Duration::from_millis(25));
                    let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = self
                        .condvar
                        .wait_timeout(guard, wait_for)
                        .unwrap_or_else(|e| e.into_inner());
                }
                Err(other) => return Err(other),
            }
        }
    }

    /// Explicitly flush all dirty CoW shards for `volume_id` to `BlobStore`, updating
    /// `committed_root` and clearing `unflushed_tail_blobs`.
    pub fn flush_volume(&self, volume_id: VolumeId) -> Result<BlobId, VolumeError> {
        self.ensure_leader_synced()?;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.check_not_fatal()?;
        let log_index = guard.last_applied_index;
        let root_blob = {
            let vol = guard
                .volumes
                .get_mut(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            vol.cow_tree.flush_dirty(
                &*self.store,
                volume_id,
                vol.next_inode,
                log_index,
                &vol.inodes,
                &vol.dirty_shards,
            )?
        };
        self.append_and_apply_locked(
            &mut guard,
            LogCommand::RootFlushed {
                volume_id,
                root_blob,
                log_index,
            },
        )?;
        self.check_not_fatal()?;
        Ok(root_blob)
    }

    pub(super) fn handle_create_volume(
        &self,
        state: &mut ServiceState,
        volume_id: VolumeId,
        config: VolumeConfig,
    ) -> Result<VolumeResponse, VolumeError> {
        if state.volumes.contains_key(&volume_id) {
            return Err(VolumeError::VolumeAlreadyExists(volume_id));
        }
        let now = self.clock.now_unix_ms();
        let (root_uid, root_gid) = config.ownership.map_to_canonical(0, 0)?;
        let mut init_inodes = BTreeMap::new();
        init_inodes.insert(
            ROOT_INODE,
            TreeInode {
                attr: InodeAttr {
                    symlink_target: None,
                    inode: ROOT_INODE,
                    parent: ROOT_INODE,
                    kind: FileKind::Directory,
                    mode: 0o755,
                    uid: root_uid,
                    gid: root_gid,
                    size: 0,
                    mtime_unix_ms: now,
                    atime_unix_ms: now,
                    nlink: 2,
                },
                entries: BTreeMap::new(),
                extents: BTreeMap::new(),
            },
        );
        let init_snap = VolumeTreeSnapshot {
            volume_id,
            next_inode: ROOT_INODE + 1,
            log_index: 0,
            inodes: init_inodes,
        };
        let (initial_root_blob, _) = init_snap.store(&*self.store)?;

        let (_, resp) = self.append_and_apply_locked(
            state,
            LogCommand::CreateVolume {
                volume_id,
                config,
                initial_root_blob,
                created_unix_ms: now,
            },
        )?;
        Ok(resp)
    }

    pub(super) fn handle_snapshot_volume(
        &self,
        state: &mut ServiceState,
        volume_id: VolumeId,
        quiesce: bool,
    ) -> Result<VolumeResponse, VolumeError> {
        let now = self.clock.now_unix_ms();
        let active_holders = {
            let vol = state
                .volumes
                .get(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            if quiesce && vol.has_active_leases() {
                Some(vol.active_lease_holders())
            } else {
                None
            }
        };

        if let Some(pending_holders) = active_holders {
            let deadline = now.saturating_add(self.config.recall_silence_ms);
            self.append_and_apply_locked(
                state,
                LogCommand::StartQuiesce {
                    volume_id,
                    issued_at_ms: now,
                    silence_deadline_ms: deadline,
                },
            )?;
            self.notify_recalls();
            return Err(VolumeError::QuiescePending { pending_holders });
        }

        // Flush any dirty CoW shards (O(dirty_shards), or O(1) no-op if already flushed).
        let log_index = state.last_applied_index;
        let (snapshot_id, root_blob) = {
            let vol = state
                .volumes
                .get_mut(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            let root_blob = vol.cow_tree.flush_dirty(
                &*self.store,
                volume_id,
                vol.next_inode,
                log_index,
                &vol.inodes,
                &vol.dirty_shards,
            )?;
            (vol.next_snapshot_id, root_blob)
        };

        let (_, resp) = self.append_and_apply_locked(
            state,
            LogCommand::CommitSnapshot {
                volume_id,
                snapshot_id,
                root_blob,
                log_index,
                created_unix_ms: now,
            },
        )?;
        Ok(resp)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_import_bucket_prefix(
        &self,
        state: &mut ServiceState,
        volume_id: VolumeId,
        grant_id: u64,
        bucket: String,
        prefix: String,
        target_dir: InodeId,
        objects: Vec<ImportedBucketObject>,
        eager: bool,
    ) -> Result<VolumeResponse, VolumeError> {
        let vol = state
            .volumes
            .get(&volume_id)
            .ok_or(VolumeError::NoSuchVolume(volume_id))?;
        let dir = vol
            .inodes
            .get(&target_dir)
            .ok_or_else(|| VolumeError::NotFound(format!("inode {target_dir}")))?;
        if dir.attr.kind != FileKind::Directory {
            return Err(VolumeError::NotDir(target_dir));
        }

        let resolved_objs: Vec<ImportedBucketObject> = if !objects.is_empty() {
            objects
        } else {
            let ext_store = self.external_store.as_deref().ok_or_else(|| {
                VolumeError::ExternalStore(
                    "external object store not configured for bucket import".into(),
                )
            })?;
            ext_store
                .list_prefix(&bucket, &prefix)?
                .into_iter()
                .map(|m| ImportedBucketObject {
                    key: m.key,
                    size: m.size,
                    pin: m.pin,
                    mtime_unix_ms: m.mtime_unix_ms,
                })
                .collect()
        };

        let mut paths = Vec::with_capacity(resolved_objs.len());
        let mut conflicts = BTreeMap::new();
        let mut file_conflicts: BTreeMap<InodeId, Vec<JobId>> = BTreeMap::new();

        for obj in resolved_objs {
            let stripped = obj
                .key
                .strip_prefix(&prefix)
                .unwrap_or(&obj.key)
                .trim_start_matches('/');
            if stripped.is_empty() {
                continue;
            }
            let rel_path: Vec<String> = stripped
                .split('/')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            if rel_path.is_empty() {
                continue;
            }
            for seg in &rel_path {
                validate_name(seg)?;
            }

            let mut node = dir;
            for (i, segment) in rel_path.iter().enumerate() {
                let child = node
                    .entries
                    .get(segment)
                    .map(|id| {
                        vol.inodes
                            .get(id)
                            .ok_or_else(|| VolumeError::NotFound(format!("inode {id}")))
                    })
                    .transpose()?;
                let last = i + 1 == rel_path.len();
                // A batched rmdir can remove an existing empty directory. A nonempty
                // directory can only be emptied under a lease covering the child itself.
                if (last || child.is_none_or(|n| n.entries.is_empty()))
                    && let Some(lease) = vol.dir_lease_for(node.attr.inode)
                {
                    conflicts.insert(lease.dir_inode, lease.job_id);
                }
                let Some(child) = child else { break };
                if last
                    && child.attr.kind == FileKind::Regular
                    && let Some(leases) = vol.file_leases.get(&child.attr.inode)
                    && !leases.is_empty()
                {
                    file_conflicts
                        .entry(child.attr.inode)
                        .or_insert_with(|| leases.keys().copied().collect());
                }
                node = child;
            }

            paths.push((obj, rel_path));
        }
        // An empty target directory can have a pending rmdir under the lease
        // covering its parent entry; recall that lease before populating it.
        if !paths.is_empty()
            && target_dir != ROOT_INODE
            && dir.entries.is_empty()
            && let Some(lease) = vol.dir_lease_for(dir.attr.parent)
        {
            conflicts.insert(lease.dir_inode, lease.job_id);
        }
        if let Some((&dir_inode, &holder_job_id)) = conflicts.first_key_value() {
            let now = self.clock.now_unix_ms();
            for root in conflicts.keys() {
                self.issue_dir_recall_locked(
                    state,
                    volume_id,
                    *root,
                    RecallReason::DirMutation,
                    now,
                )?;
            }
            return Err(VolumeError::DirLeasePendingRecall {
                dir_inode,
                holder_job_id,
            });
        }

        if let Some((inode, holder_job_id)) = file_conflicts
            .first_key_value()
            .map(|(&inode, holders)| (inode, holders[0]))
        {
            let now = self.clock.now_unix_ms();
            for (ino, targets) in file_conflicts {
                self.issue_file_recall_locked(
                    state,
                    volume_id,
                    ino,
                    targets,
                    RecallReason::TruncateConflict,
                    now,
                )?;
            }
            return Err(VolumeError::LeasePendingRecall {
                inode,
                holder_job_id,
            });
        }

        validate_import(
            vol,
            target_dir,
            paths.iter().map(|(obj, path)| (path.as_slice(), obj.size)),
        )?;
        let cap = DEFAULT_BLOB_CAP as u64;
        let mut files = Vec::with_capacity(paths.len());
        for (obj, rel_path) in paths {
            let mut extents = Vec::new();
            if obj.size > 0 {
                if eager {
                    let ext_store = self.external_store.as_deref().ok_or_else(|| {
                        VolumeError::ExternalStore(
                            "external object store not configured for eager bucket import".into(),
                        )
                    })?;
                    let raw =
                        ext_store.get_range_pinned(&bucket, &obj.key, &obj.pin, 0, obj.size)?;
                    let mut off = 0u64;
                    for chunk in raw.chunks(DEFAULT_BLOB_CAP) {
                        let (blob_id, _) = self.store.put_data(chunk)?;
                        let len = chunk.len() as u64;
                        extents.push(ExtentDelta {
                            file_offset: off,
                            len,
                            backing: ExtentBacking::Blob(BlobSlice {
                                blob_id,
                                offset: 0,
                                len: chunk.len() as u32,
                            }),
                        });
                        off += len;
                    }
                } else {
                    let mut off = 0u64;
                    while off < obj.size {
                        let chunk = cap.min(obj.size - off);
                        extents.push(ExtentDelta {
                            file_offset: off,
                            len: chunk,
                            backing: ExtentBacking::External(ExternalExtentRef {
                                grant_id,
                                bucket: bucket.clone(),
                                key: obj.key.clone(),
                                pin: obj.pin.clone(),
                                offset: off,
                                len: chunk,
                            }),
                        });
                        off += chunk;
                    }
                }
            }

            files.push(ResolvedImportFile {
                rel_path,
                size: obj.size,
                mtime_unix_ms: obj.mtime_unix_ms,
                extents,
            });
        }

        let now = self.clock.now_unix_ms();
        let (_, resp) = self.append_and_apply_locked(
            state,
            LogCommand::ApplyImport {
                volume_id,
                target_dir,
                now_unix_ms: now,
                files,
            },
        )?;
        self.maybe_auto_flush_locked(state, volume_id)?;
        Ok(resp)
    }

    pub(super) fn handle_export_bucket_prefix(
        &self,
        state: &mut ServiceState,
        volume_id: VolumeId,
        bucket: String,
        prefix: String,
        source_dir: InodeId,
    ) -> Result<VolumeResponse, VolumeError> {
        let ext_store = self.external_store.as_deref().ok_or_else(|| {
            VolumeError::ExternalStore(
                "external object store not configured for bucket export".into(),
            )
        })?;

        // Step 1: Collect all files under `source_dir` and their target object keys.
        let export_files = {
            let vol = state
                .volumes
                .get(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            let dir = vol
                .inodes
                .get(&source_dir)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {source_dir}")))?;
            if dir.attr.kind != FileKind::Directory {
                return Err(VolumeError::NotDir(source_dir));
            }
            let mut collected = Vec::new();
            collect_export_files(vol, source_dir, "", &mut collected)?;
            collected
        };

        let mut target_keys: BTreeSet<(String, String)> = BTreeSet::new();
        let mut export_plan: Vec<(String, TreeInode)> = Vec::with_capacity(export_files.len());
        for (rel_path, node) in export_files {
            let key = join_bucket_key(&prefix, &rel_path);
            target_keys.insert((bucket.clone(), key.clone()));
            export_plan.push((key, node));
        }

        // Step 2: Materialize EVERY external extent in ANY retained snapshot or live volume
        // referencing `(bucket, key)` in `target_keys` into immutable BlobStore data blobs
        // BEFORE overwriting any bucket object (`B:F17.2`)!
        let mut rewritten_snapshots: Vec<(VolumeId, SnapshotId, BlobId)> = Vec::new();
        let mut materialized_extents: Vec<MaterializedLiveExtent> = Vec::new();
        let mut materialized_count = 0u64;

        for (&vid, vol) in &state.volumes {
            // 2a. Check every retained snapshot root.
            for snap in &vol.snapshots {
                let (mut tree_snap, _) = VolumeTreeSnapshot::load(&*self.store, snap.root_blob)?;
                let mut snap_dirty = false;
                for node in tree_snap.inodes.values_mut() {
                    for ext in node.extents.values_mut() {
                        if let ExtentBacking::External(ext_ref) = &ext.backing
                            && target_keys.contains(&(ext_ref.bucket.clone(), ext_ref.key.clone()))
                        {
                            let raw = ext_store.get_range_pinned(
                                &ext_ref.bucket,
                                &ext_ref.key,
                                &ext_ref.pin,
                                ext_ref.offset,
                                ext_ref.len,
                            )?;
                            let (blob_id, _) = self.store.put_data(&raw)?;
                            ext.backing = ExtentBacking::Blob(BlobSlice {
                                blob_id,
                                offset: 0,
                                len: raw.len() as u32,
                            });
                            snap_dirty = true;
                            materialized_count += 1;
                        }
                    }
                }
                if snap_dirty {
                    let (new_root, _) = tree_snap.store(&*self.store)?;
                    rewritten_snapshots.push((vid, snap.snapshot_id, new_root));
                }
            }

            // 2b. Check every live inode in this volume (including other volumes and unmodified
            // files in the exporting volume so no live inode keeps a broken old ETag pin!).
            for node in vol.inodes.values() {
                for ext in node.extents.values() {
                    if let ExtentBacking::External(ext_ref) = &ext.backing
                        && target_keys.contains(&(ext_ref.bucket.clone(), ext_ref.key.clone()))
                    {
                        let raw = ext_store.get_range_pinned(
                            &ext_ref.bucket,
                            &ext_ref.key,
                            &ext_ref.pin,
                            ext_ref.offset,
                            ext_ref.len,
                        )?;
                        let (blob_id, _) = self.store.put_data(&raw)?;
                        materialized_extents.push(MaterializedLiveExtent {
                            volume_id: vid,
                            inode: node.attr.inode,
                            file_offset: ext.file_offset,
                            new_backing: ExtentBacking::Blob(BlobSlice {
                                blob_id,
                                offset: 0,
                                len: raw.len() as u32,
                            }),
                        });
                        materialized_count += 1;
                    }
                }
            }
        }

        let rewritten_snapshot_count = rewritten_snapshots.len() as u64;
        if !rewritten_snapshots.is_empty() || !materialized_extents.is_empty() {
            self.append_and_apply_locked(
                state,
                LogCommand::ExportMaterialized {
                    rewritten_snapshots,
                    materialized_extents,
                },
            )?;
        }

        // Step 3: Read current live file bytes (now safely backed by BlobStore or unconflicted
        // external pins) and write each object to the destination bucket prefix!
        let now = self.clock.now_unix_ms();
        let mut files_exported = 0u64;
        let mut bytes_exported = 0u64;

        for (key, orig_node) in export_plan {
            let current_node = state
                .volumes
                .get(&volume_id)
                .and_then(|v| v.inodes.get(&orig_node.attr.inode))
                .cloned()
                .unwrap_or(orig_node);
            let data = read_inode_bytes(&*self.store, Some(ext_store), &current_node)?;
            ext_store.put_object(&bucket, &key, &data, now)?;
            files_exported += 1;
            bytes_exported += data.len() as u64;
        }

        Ok(VolumeResponse::ExportBucket {
            files_exported,
            bytes_exported,
            materialized_extents: materialized_count,
            rewritten_snapshots: rewritten_snapshot_count,
        })
    }
}

fn join_bucket_key(prefix: &str, rel_path: &str) -> String {
    if prefix.is_empty() {
        rel_path.to_owned()
    } else if prefix.ends_with('/') {
        format!("{prefix}{rel_path}")
    } else {
        format!("{prefix}/{rel_path}")
    }
}

fn collect_export_files(
    vol: &VolumeState,
    dir_ino: InodeId,
    cur_rel: &str,
    out: &mut Vec<(String, TreeInode)>,
) -> Result<(), VolumeError> {
    let dir = vol
        .inodes
        .get(&dir_ino)
        .ok_or_else(|| VolumeError::NotFound(format!("inode {dir_ino}")))?;
    for (name, &child_ino) in &dir.entries {
        let child = vol
            .inodes
            .get(&child_ino)
            .ok_or_else(|| VolumeError::NotFound(format!("inode {child_ino}")))?;
        let next_rel = if cur_rel.is_empty() {
            name.clone()
        } else {
            format!("{cur_rel}/{name}")
        };
        match child.attr.kind {
            FileKind::Regular => out.push((next_rel, child.clone())),
            FileKind::Directory => collect_export_files(vol, child_ino, &next_rel, out)?,
            FileKind::Symlink => {}
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Read-only execution and dry-run validation
// ---------------------------------------------------------------------------
