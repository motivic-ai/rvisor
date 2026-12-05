//! In-memory state types for [`VolumeService`](super::VolumeService).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use rvisor_blob::BlobStore;
use rvisor_protocol::{BlobId, JobId, PlacementEpoch, ProjectId};

use super::apply::take_inode;
use super::command::validate_name;
use super::snapshot::load_recovery_tree;
use super::{DEFAULT_FLUSH_THRESHOLD_OPS, SnapshotRecord};
use crate::error::{QuotaKind, VolumeError};
use crate::proto::{
    DirLeaseEpoch, ExtentBacking, FileKind, InodeAttr, InodeId, LeaseEpoch, LeaseMode, LockKind,
    ROOT_INODE, RecallNotice, RecallReason, SessionId, SnapshotId, VolumeConfig, VolumeId,
    VolumeResponse,
};
use crate::tree::{CowVolumeTree, TreeInode, shard_for_inode};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct RecallState {
    pub(super) issued_at_ms: u64,
    pub(super) silence_deadline_ms: u64,
    pub(super) last_bytes_remaining: Option<u64>,
    pub(super) reason: RecallReason,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct FileLeaseState {
    pub(super) job_id: JobId,
    pub(super) mode: LeaseMode,
    pub(super) epoch: LeaseEpoch,
    pub(super) recall: Option<RecallState>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct DirLeaseState {
    pub(super) dir_inode: InodeId,
    pub(super) job_id: JobId,
    pub(super) epoch: DirLeaseEpoch,
    pub(super) ino_start: InodeId,
    pub(super) ino_count: u32,
    pub(super) used_inodes: BTreeSet<InodeId>,
    pub(super) nested_dirs: BTreeSet<InodeId>,
    pub(super) granted_at_ms: u64,
    pub(super) recall: Option<RecallState>,
}

/// Inclusive byte interval `[lo, hi]` held under a `Shared` or `Exclusive` advisory lock.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) struct LockedInterval {
    pub(super) kind: LockKind,
    pub(super) lo: u64,
    pub(super) hi: u64,
}

#[derive(Clone, Debug)]
pub(super) struct SessionState {
    pub(super) session_id: SessionId,
    pub(super) tenant_id: ProjectId,
    pub(super) placement_epoch: PlacementEpoch,
    pub(super) client_instance: u64,
    pub(super) snapshot_root: Option<BlobId>,
    pub(super) applied_seqs: BTreeMap<u64, VolumeResponse>,
}

#[derive(Clone, Debug)]
pub(super) struct VolumeState {
    pub(super) config: VolumeConfig,
    pub(super) next_inode: InodeId,
    pub(super) next_lease_epoch: LeaseEpoch,
    pub(super) next_snapshot_id: SnapshotId,
    pub(super) inodes: BTreeMap<InodeId, TreeInode>,
    pub(super) used_bytes: u64,
    pub(super) used_inodes: u64,
    pub(super) cow_tree: CowVolumeTree,
    pub(super) dirty_shards: BTreeSet<u64>,
    pub(super) dirty_ops: u32,
    pub(super) unflushed_tail_blobs: BTreeSet<BlobId>,
    pub(super) snapshots: Vec<SnapshotRecord>,
    pub(super) file_leases: BTreeMap<InodeId, BTreeMap<JobId, FileLeaseState>>,
    pub(super) dir_leases: BTreeMap<InodeId, DirLeaseState>,
    pub(super) dir_lease_owner_by_inode: BTreeMap<InodeId, InodeId>,
    pub(super) locks: BTreeMap<InodeId, BTreeMap<(JobId, u64), Vec<LockedInterval>>>,
    pub(super) quiescing: bool,
}

pub(super) fn checked_quota_usage(
    kind: QuotaKind,
    used: u64,
    additional: u64,
    limit: u64,
) -> Result<u64, VolumeError> {
    let next = used
        .checked_add(additional)
        .ok_or(VolumeError::QuotaExceeded {
            kind,
            used: u64::MAX,
            limit,
        })?;
    if limit != 0 && next > limit {
        return Err(VolumeError::QuotaExceeded {
            kind,
            used: next,
            limit,
        });
    }
    Ok(next)
}

impl VolumeState {
    pub(super) fn new(config: VolumeConfig, created_unix_ms: u64, cow_tree: CowVolumeTree) -> Self {
        let (root_uid, root_gid) = config.ownership.map_to_canonical(0, 0).unwrap_or((0, 0));
        let root_node = TreeInode {
            attr: InodeAttr {
                symlink_target: None,
                inode: ROOT_INODE,
                parent: ROOT_INODE,
                kind: FileKind::Directory,
                mode: 0o755,
                uid: root_uid,
                gid: root_gid,
                size: 0,
                mtime_unix_ms: created_unix_ms,
                atime_unix_ms: created_unix_ms,
                nlink: 2,
            },
            entries: BTreeMap::new(),
            extents: BTreeMap::new(),
        };
        let mut inodes = BTreeMap::new();
        inodes.insert(ROOT_INODE, root_node);
        Self {
            config,
            next_inode: ROOT_INODE + 1,
            next_lease_epoch: 1,
            next_snapshot_id: 1,
            inodes,
            used_bytes: 0,
            used_inodes: 1,
            cow_tree,
            dirty_shards: BTreeSet::new(),
            dirty_ops: 0,
            unflushed_tail_blobs: BTreeSet::new(),
            snapshots: Vec::new(),
            file_leases: BTreeMap::new(),
            dir_leases: BTreeMap::new(),
            dir_lease_owner_by_inode: BTreeMap::new(),
            locks: BTreeMap::new(),
            quiescing: false,
        }
    }

    pub(super) fn recover_tree_root(
        &mut self,
        store: &dyn BlobStore,
        root: BlobId,
        index: u64,
    ) -> Result<(), VolumeError> {
        if let Some(cow) = load_recovery_tree(store, root)? {
            self.cow_tree = cow;
        } else {
            self.cow_tree.committed_root = root;
            self.cow_tree.committed_log_index = index;
        }
        Ok(())
    }

    pub(super) fn flush_threshold(&self) -> u32 {
        if self.config.flush_threshold_ops == 0 {
            DEFAULT_FLUSH_THRESHOLD_OPS
        } else {
            self.config.flush_threshold_ops
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn create_directory_or_symlink(
        &mut self,
        parent: InodeId,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
        now_ms: u64,
        reserved_inode: Option<InodeId>,
        target: Option<&[u8]>,
    ) -> Result<InodeAttr, VolumeError> {
        validate_name(name)?;
        if target.is_some_and(|t| !crate::proto::valid_symlink_target(t)) {
            return Err(VolumeError::InvalidArgument(
                "invalid symlink target".into(),
            ));
        }
        let size = target.map_or(0, |t| t.len() as u64);
        let parent_node = self
            .inodes
            .get(&parent)
            .ok_or_else(|| VolumeError::NotFound(format!("inode {parent}")))?;
        if parent_node.attr.kind != FileKind::Directory {
            return Err(VolumeError::NotDir(parent));
        }
        if parent_node.entries.contains_key(name) {
            return Err(VolumeError::AlreadyExists(format!("{parent}/{name}")));
        }
        let used_inodes = self.check_inode_quota(1)?;
        let used_bytes = self.check_byte_quota(size)?;
        let (mapped_uid, mapped_gid) = self.config.ownership.map_to_canonical(uid, gid)?;
        let ino = match reserved_inode {
            Some(ino) => ino,
            None => take_inode(&mut self.next_inode)?,
        };
        let attr = InodeAttr {
            symlink_target: target.map(<[u8]>::to_vec),
            inode: ino,
            parent,
            kind: if target.is_some() {
                FileKind::Symlink
            } else {
                FileKind::Directory
            },
            mode,
            uid: mapped_uid,
            gid: mapped_gid,
            size,
            mtime_unix_ms: now_ms,
            atime_unix_ms: now_ms,
            nlink: if target.is_some() { 1 } else { 2 },
        };
        self.inodes.insert(
            ino,
            TreeInode {
                attr: attr.clone(),
                entries: BTreeMap::new(),
                extents: BTreeMap::new(),
            },
        );
        let p = self.inodes.get_mut(&parent).expect("parent exists");
        p.entries.insert(name.to_owned(), ino);
        if target.is_none() {
            p.attr.nlink = p.attr.nlink.saturating_add(1);
        }
        p.attr.mtime_unix_ms = now_ms;
        self.used_inodes = used_inodes;
        self.used_bytes = used_bytes;
        self.mark_dirty_inode(parent);
        self.mark_dirty_inode(ino);
        Ok(attr)
    }

    pub(super) fn alloc_lease_epoch(&mut self) -> LeaseEpoch {
        let ep = self.next_lease_epoch;
        self.next_lease_epoch = self.next_lease_epoch.saturating_add(1);
        ep
    }

    pub(super) fn mark_dirty_inode(&mut self, inode: InodeId) {
        self.dirty_shards.insert(shard_for_inode(inode));
        self.dirty_ops = self.dirty_ops.saturating_add(1);
    }

    pub(super) fn record_backing_blobs(&mut self, backing: &ExtentBacking) {
        if let ExtentBacking::Blob(slice) = backing {
            self.unflushed_tail_blobs.insert(slice.blob_id);
        }
    }

    pub(super) fn has_active_leases(&self) -> bool {
        !self.dir_leases.is_empty() || self.file_leases.values().any(|m| !m.is_empty())
    }

    pub(super) fn active_lease_holders(&self) -> Vec<JobId> {
        let mut holders = BTreeSet::new();
        for leases in self.file_leases.values() {
            for &job_id in leases.keys() {
                holders.insert(job_id);
            }
        }
        for dl in self.dir_leases.values() {
            holders.insert(dl.job_id);
        }
        holders.into_iter().collect()
    }

    pub(super) fn check_inode_quota(&self, additional: u64) -> Result<u64, VolumeError> {
        checked_quota_usage(
            QuotaKind::Inodes,
            self.used_inodes,
            additional,
            self.config.max_inodes,
        )
    }

    pub(super) fn check_byte_quota(&self, additional: u64) -> Result<u64, VolumeError> {
        checked_quota_usage(
            QuotaKind::Bytes,
            self.used_bytes,
            additional,
            self.config.max_bytes,
        )
    }

    pub(super) fn return_inode_quota(&mut self, size: u64) -> Result<(), VolumeError> {
        let inodes = self
            .used_inodes
            .checked_sub(1)
            .ok_or_else(|| VolumeError::CorruptLog("inode quota underflow".into()))?;
        let bytes = self
            .used_bytes
            .checked_sub(size)
            .ok_or_else(|| VolumeError::CorruptLog("byte quota underflow".into()))?;
        self.used_inodes = inodes;
        self.used_bytes = bytes;
        Ok(())
    }

    pub(super) fn remove_dir_lease(&mut self, dir_inode: InodeId) {
        if let Some(dl) = self.dir_leases.remove(&dir_inode) {
            self.dir_lease_owner_by_inode.remove(&dl.dir_inode);
            for nested in dl.nested_dirs {
                self.dir_lease_owner_by_inode.remove(&nested);
            }
        }
    }

    /// Clean up directory lease bookkeeping for a directory inode that has been
    /// deleted (unlinked or replaced as an empty destination in `Rename`).
    ///
    /// If `dir_inode` holds its own root lease, removes that lease (and any nested
    /// dirs). Otherwise, if `dir_inode` is a nested directory belonging to an
    /// enclosing root lease, detaches it from `nested_dirs` and
    /// `dir_lease_owner_by_inode`.
    pub(super) fn remove_deleted_dir_lease(&mut self, dir_inode: InodeId) {
        if self.dir_leases.contains_key(&dir_inode) {
            self.remove_dir_lease(dir_inode);
        } else if let Some(owner_root) = self.dir_lease_owner_by_inode.remove(&dir_inode)
            && let Some(dl) = self.dir_leases.get_mut(&owner_root)
        {
            dl.nested_dirs.remove(&dir_inode);
        }
    }

    /// Detach `start_dir` and any descendant directories belonging to `old_root`
    /// from `old_root`'s `nested_dirs` and `dir_lease_owner_by_inode` (cycle-safe),
    /// leaving any directory that holds its own separate root lease intact.
    pub(super) fn detach_dir_subtree_from_lease(&mut self, start_dir: InodeId, old_root: InodeId) {
        let mut visited = BTreeSet::new();
        let mut stack = vec![start_dir];
        let mut to_detach = Vec::new();
        while let Some(dir_ino) = stack.pop() {
            if !visited.insert(dir_ino) {
                continue;
            }
            if dir_ino != old_root && self.dir_lease_owner_by_inode.get(&dir_ino) == Some(&old_root)
            {
                to_detach.push(dir_ino);
            }
            if let Some(node) = self.inodes.get(&dir_ino) {
                for &child_ino in node.entries.values() {
                    if self
                        .inodes
                        .get(&child_ino)
                        .is_some_and(|c| c.attr.kind == FileKind::Directory)
                    {
                        stack.push(child_ino);
                    }
                }
            }
        }
        if let Some(dl) = self.dir_leases.get_mut(&old_root) {
            for &d in &to_detach {
                dl.nested_dirs.remove(&d);
            }
        }
        for d in to_detach {
            self.dir_lease_owner_by_inode.remove(&d);
        }
    }

    pub(super) fn dir_lease_for(&self, dir_inode: InodeId) -> Option<&DirLeaseState> {
        let &root_dir = self.dir_lease_owner_by_inode.get(&dir_inode)?;
        self.dir_leases.get(&root_dir)
    }

    pub(super) fn exclusive_file_holder(&self, inode: InodeId) -> Option<JobId> {
        self.file_leases
            .get(&inode)?
            .iter()
            .find_map(|(&job, lease)| (lease.mode == LeaseMode::Exclusive).then_some(job))
    }

    pub(super) fn conflicting_dir_lease(
        &self,
        dir_inode: InodeId,
        caller: JobId,
    ) -> Option<(InodeId, JobId)> {
        let dl = self.dir_lease_for(dir_inode)?;
        if dl.job_id != caller {
            Some((dl.dir_inode, dl.job_id))
        } else {
            None
        }
    }
}

pub(super) const MIN_RECALL_HEAP_COMPACT_THRESHOLD: usize = 4096;

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum RecallExpiryTarget {
    File {
        inode: InodeId,
        job_id: JobId,
        epoch: LeaseEpoch,
    },
    Dir {
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
    },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct RecallExpiryEntry {
    pub(super) deadline_ms: u64,
    pub(super) volume_id: VolumeId,
    pub(super) target: RecallExpiryTarget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PauseState {
    pub(super) until_unix_ms: u64,
    pub(super) announced_epoch: PlacementEpoch,
}

#[derive(Clone, Default)]
pub(super) struct ServiceState {
    pub(super) last_applied_index: u64,
    pub(super) next_session_id: SessionId,
    pub(super) volumes: BTreeMap<VolumeId, VolumeState>,
    pub(super) active_sessions: BTreeMap<(VolumeId, JobId), SessionState>,
    pub(super) session_to_key: BTreeMap<SessionId, (VolumeId, JobId)>,
    pub(super) fenced_sessions: BTreeSet<SessionId>,
    pub(super) pauses: BTreeMap<JobId, PauseState>,
    pub(super) leader_grace_until_ms: u64,
    /// Recall-only min-heap keyed by conservative lower-bound deadline (`deadline_ms <= effective_deadline`).
    /// Keeps `tick_timeouts_locked()` O(1) on the uncontended RPC hot path (empty heap) and O(k log R)
    /// when `k` recalls expire, without touching non-recalled leases.
    pub(super) recall_heap: BinaryHeap<Reverse<RecallExpiryEntry>>,
    pub(super) recall_heap_compact_at: usize,
    /// Monotonic counter (starting at 1) bumped whenever any volume's committed tree root,
    /// retained snapshot root, or unflushed tail blob set changes. Included in
    /// `VolumeResponse::AllGcRoots` so multi-page GC root walks detect concurrent root-set
    /// mutations and retry or fail closed instead of observing torn pages.
    pub(super) root_set_epoch: u64,
}

impl ServiceState {
    pub(super) fn new() -> Self {
        Self {
            next_session_id: 1,
            recall_heap_compact_at: MIN_RECALL_HEAP_COMPACT_THRESHOLD,
            root_set_epoch: 1,
            ..Self::default()
        }
    }

    pub(super) fn bump_root_set_epoch(&mut self) {
        self.root_set_epoch = self.root_set_epoch.saturating_add(1);
    }

    pub(super) fn schedule_recall_expiry(
        &mut self,
        deadline_ms: u64,
        volume_id: VolumeId,
        target: RecallExpiryTarget,
    ) {
        self.recall_heap.push(Reverse(RecallExpiryEntry {
            deadline_ms,
            volume_id,
            target,
        }));
        if self.recall_heap.len() >= self.recall_heap_compact_at {
            self.compact_recall_heap();
        }
    }

    /// Reschedule every pending file and directory recall held by `job_id` across all
    /// volumes at its current [`effective_recall_deadline`]. When `min_silence_deadline_ms`
    /// is `Some(floor)`, each recall's `silence_deadline_ms` is raised to at least `floor`
    /// before computing the effective deadline.
    pub(super) fn reschedule_job_recalls(
        &mut self,
        job_id: JobId,
        min_silence_deadline_ms: Option<u64>,
    ) {
        let pauses = &self.pauses;
        let leader_grace_until_ms = self.leader_grace_until_ms;
        let mut rescheduled = Vec::new();
        for (&vid, v) in &mut self.volumes {
            for (&inode, holders) in &mut v.file_leases {
                if let Some(lease) = holders.get_mut(&job_id)
                    && let Some(recall) = &mut lease.recall
                {
                    if let Some(floor) = min_silence_deadline_ms {
                        recall.silence_deadline_ms = recall.silence_deadline_ms.max(floor);
                    }
                    let eff_deadline =
                        effective_recall_deadline(recall, job_id, pauses, leader_grace_until_ms);
                    rescheduled.push((
                        eff_deadline,
                        vid,
                        RecallExpiryTarget::File {
                            inode,
                            job_id,
                            epoch: lease.epoch,
                        },
                    ));
                }
            }
            for (&dir_inode, dl) in &mut v.dir_leases {
                if dl.job_id == job_id
                    && let Some(recall) = &mut dl.recall
                {
                    if let Some(floor) = min_silence_deadline_ms {
                        recall.silence_deadline_ms = recall.silence_deadline_ms.max(floor);
                    }
                    let eff_deadline =
                        effective_recall_deadline(recall, job_id, pauses, leader_grace_until_ms);
                    rescheduled.push((
                        eff_deadline,
                        vid,
                        RecallExpiryTarget::Dir {
                            dir_inode,
                            epoch: dl.epoch,
                        },
                    ));
                }
            }
        }
        for (deadline, vid, target) in rescheduled {
            self.schedule_recall_expiry(deadline, vid, target);
        }
    }

    pub(super) fn compact_recall_heap(&mut self) {
        let volumes = &self.volumes;
        self.recall_heap.retain(|Reverse(entry)| {
            let Some(vol) = volumes.get(&entry.volume_id) else {
                return false;
            };
            match entry.target {
                RecallExpiryTarget::File {
                    inode,
                    job_id,
                    epoch,
                } => vol
                    .file_leases
                    .get(&inode)
                    .and_then(|m| m.get(&job_id))
                    .is_some_and(|l| l.epoch == epoch && l.recall.is_some()),
                RecallExpiryTarget::Dir { dir_inode, epoch } => vol
                    .dir_leases
                    .get(&dir_inode)
                    .is_some_and(|dl| dl.epoch == epoch && dl.recall.is_some()),
            }
        });
        self.recall_heap_compact_at = self
            .recall_heap
            .len()
            .saturating_mul(4)
            .max(MIN_RECALL_HEAP_COMPACT_THRESHOLD);
    }

    /// Collect a deterministic [`RecallNotice`] for every currently held file lease and directory
    /// lease of `(volume_id, job_id)` that has a pending recall.
    ///
    /// Because this is a pure read of active lease state rather than a destructive pop, repeated
    /// `PollRecalls` calls return the same notices until each lease is released, downgraded, or
    /// revoked.
    pub(super) fn pending_recalls(&self, volume_id: VolumeId, job_id: JobId) -> Vec<RecallNotice> {
        let Some(vol) = self.volumes.get(&volume_id) else {
            return Vec::new();
        };
        let mut notices = Vec::new();
        for (&inode, holders) in &vol.file_leases {
            if let Some(lease) = holders.get(&job_id)
                && let Some(recall) = &lease.recall
            {
                notices.push(RecallNotice::FileRecall {
                    volume_id,
                    inode,
                    epoch: lease.epoch,
                    reason: recall.reason,
                });
            }
        }
        for (&dir_inode, dl) in &vol.dir_leases {
            if dl.job_id == job_id
                && let Some(recall) = &dl.recall
            {
                notices.push(RecallNotice::DirRecall {
                    volume_id,
                    dir_inode,
                    epoch: dl.epoch,
                    reason: recall.reason,
                });
            }
        }
        notices
    }

    pub(super) fn resolve_session(
        &self,
        session_id: SessionId,
    ) -> Result<(VolumeId, JobId), VolumeError> {
        if self.fenced_sessions.contains(&session_id) {
            return Err(VolumeError::StaleSession(session_id));
        }
        self.session_to_key
            .get(&session_id)
            .copied()
            .ok_or(VolumeError::StaleSession(session_id))
    }
}

pub(super) fn effective_recall_deadline(
    recall: &RecallState,
    job_id: JobId,
    pauses: &BTreeMap<JobId, PauseState>,
    leader_grace_until_ms: u64,
) -> u64 {
    let pause_until = pauses.get(&job_id).map_or(0, |p| p.until_unix_ms);
    recall
        .silence_deadline_ms
        .max(pause_until)
        .max(leader_grace_until_ms)
}
