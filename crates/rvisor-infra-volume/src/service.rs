//! Per-volume replicated metadata state machine (`V1`, `V3`, `V4`, `V5`, `V6`).
//!
//! All state mutations pass through [`VolumeLog`] before updating in-memory state so restarts
//! and leader failovers replay deterministically. Copy-on-write [`VolumeTreeNode`](rvisor_blob::IndexKind::VolumeTreeNode)
//! index blobs keep live volumes and snapshots discoverable as garbage-collection roots from
//! envelopes alone.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobSlice, BlobStore, DEFAULT_BLOB_CAP, MemoryStore};
use rvisor_protocol::{BlobId, JobId, LeaderTerm, PlacementEpoch, TenantId, WireError};

use crate::bucket::ExternalObjectStore;
use crate::clock::{Clock, SystemClock};
use crate::error::{QuotaKind, VolumeError};
use crate::log::{VolumeLog, crc32c_update};
use crate::proto::{
    BinReader, BinWriter, ByteRangeLock, DEFAULT_EXTENT_PAGE_BYTES, DirBatchOp, DirEntry,
    DirLeaseEpoch, EXTENT_ALIGN, Extent, ExtentBacking, ExtentDelta, ExternalExtentRef, FileKind,
    HeldLease, ImportedBucketObject, InodeAttr, InodeId, LeaseEpoch, LeaseMode, LockKind,
    LockResult, MAX_EXTENT_PAGE_BYTES, MAX_GC_ROOTS_PAGE, MAX_LOCK_EXTENT_VERSIONS, ROOT_INODE,
    RecallNotice, RecallReason, SessionId, SnapshotId, VolumeConfig, VolumeGcRoots, VolumeId,
    VolumeRequest, VolumeRequestEnvelope, VolumeResponse, decode_extent, decode_extent_backing,
    decode_extent_delta, decode_held_lease, decode_inode_attr, decode_request, decode_response,
    decode_volume_config, encode_extent, encode_extent_backing, encode_extent_delta,
    encode_held_lease, encode_inode_attr, encode_request, encode_response, encode_volume_config,
    pack_extent_page, validate_extent_wire_limits, validate_response_wire_limits,
    validate_wire_len, validate_wire_str,
};
use crate::tree::{CowVolumeTree, TreeInode, VolumeTreeSnapshot, shard_for_inode};

const LOG_CMD_VERSION: u16 = 6;
const DEFAULT_FLUSH_THRESHOLD_OPS: u32 = 64;

/// Tunable policy parameters for [`VolumeService`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VolumeServiceConfig {
    /// Silence deadline in milliseconds before a non-responsive lease holder is revoked.
    /// Evaluated when proposing recalls, resumes, and progress renewals; never read while
    /// applying committed log records.
    pub recall_silence_ms: u64,
    /// Grace extension applied to all active lease and recall timers after a leader change.
    pub leader_grace_ms: u64,
    /// Maximum operations allowed in a single [`VolumeRequest::PublishDirBatch`]. Checked when
    /// the request is admitted, never when a committed batch is applied.
    pub max_dir_batch_ops: usize,
    /// Maximum cached applied-sequence replies retained per active session. Recorded on each
    /// proposed session op so every applying node trims `applied_seqs` identically.
    pub max_session_dedup_entries: usize,
    /// Maximum inode ids one [`VolumeRequest::AcquireDirLease`] may reserve. Checked when the
    /// request is admitted, never when a committed grant is applied.
    pub max_dir_lease_inodes: u32,
}

impl Default for VolumeServiceConfig {
    fn default() -> Self {
        Self {
            recall_silence_ms: 5_000,
            leader_grace_ms: 10_000,
            max_dir_batch_ops: 1024,
            max_session_dedup_entries: 1024,
            max_dir_lease_inodes: 65_536,
        }
    }
}

/// Persisted snapshot metadata retained inside a volume.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotRecord {
    pub snapshot_id: SnapshotId,
    pub root_blob: BlobId,
    pub log_index: u64,
    pub created_unix_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RecallState {
    issued_at_ms: u64,
    silence_deadline_ms: u64,
    last_bytes_remaining: Option<u64>,
    reason: RecallReason,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FileLeaseState {
    job_id: JobId,
    mode: LeaseMode,
    epoch: LeaseEpoch,
    recall: Option<RecallState>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct DirLeaseState {
    dir_inode: InodeId,
    job_id: JobId,
    epoch: DirLeaseEpoch,
    ino_start: InodeId,
    ino_count: u32,
    used_inodes: BTreeSet<InodeId>,
    nested_dirs: BTreeSet<InodeId>,
    granted_at_ms: u64,
    recall: Option<RecallState>,
}

/// Inclusive byte interval `[lo, hi]` held under a `Shared` or `Exclusive` advisory lock.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct LockedInterval {
    kind: LockKind,
    lo: u64,
    hi: u64,
}

#[derive(Clone, Debug)]
struct SessionState {
    session_id: SessionId,
    tenant_id: TenantId,
    placement_epoch: PlacementEpoch,
    client_instance: u64,
    applied_seqs: BTreeMap<u64, VolumeResponse>,
}

#[derive(Clone, Debug)]
struct VolumeState {
    config: VolumeConfig,
    next_inode: InodeId,
    next_lease_epoch: LeaseEpoch,
    next_snapshot_id: SnapshotId,
    inodes: BTreeMap<InodeId, TreeInode>,
    used_bytes: u64,
    used_inodes: u64,
    cow_tree: CowVolumeTree,
    dirty_shards: BTreeSet<u64>,
    dirty_ops: u32,
    unflushed_tail_blobs: BTreeSet<BlobId>,
    snapshots: Vec<SnapshotRecord>,
    file_leases: BTreeMap<InodeId, BTreeMap<JobId, FileLeaseState>>,
    dir_leases: BTreeMap<InodeId, DirLeaseState>,
    dir_lease_owner_by_inode: BTreeMap<InodeId, InodeId>,
    locks: BTreeMap<InodeId, BTreeMap<(JobId, u64), Vec<LockedInterval>>>,
    quiescing: bool,
}

fn checked_quota_usage(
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
    fn new(config: VolumeConfig, created_unix_ms: u64, cow_tree: CowVolumeTree) -> Self {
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

    fn recover_tree_root(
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

    fn flush_threshold(&self) -> u32 {
        if self.config.flush_threshold_ops == 0 {
            DEFAULT_FLUSH_THRESHOLD_OPS
        } else {
            self.config.flush_threshold_ops
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create_directory_or_symlink(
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

    fn alloc_lease_epoch(&mut self) -> LeaseEpoch {
        let ep = self.next_lease_epoch;
        self.next_lease_epoch = self.next_lease_epoch.saturating_add(1);
        ep
    }

    fn mark_dirty_inode(&mut self, inode: InodeId) {
        self.dirty_shards.insert(shard_for_inode(inode));
        self.dirty_ops = self.dirty_ops.saturating_add(1);
    }

    fn record_backing_blobs(&mut self, backing: &ExtentBacking) {
        if let ExtentBacking::Blob(slice) = backing {
            self.unflushed_tail_blobs.insert(slice.blob_id);
        }
    }

    fn has_active_leases(&self) -> bool {
        !self.dir_leases.is_empty() || self.file_leases.values().any(|m| !m.is_empty())
    }

    fn active_lease_holders(&self) -> Vec<JobId> {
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

    fn check_inode_quota(&self, additional: u64) -> Result<u64, VolumeError> {
        checked_quota_usage(
            QuotaKind::Inodes,
            self.used_inodes,
            additional,
            self.config.max_inodes,
        )
    }

    fn check_byte_quota(&self, additional: u64) -> Result<u64, VolumeError> {
        checked_quota_usage(
            QuotaKind::Bytes,
            self.used_bytes,
            additional,
            self.config.max_bytes,
        )
    }

    fn return_inode_quota(&mut self, size: u64) -> Result<(), VolumeError> {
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

    fn remove_dir_lease(&mut self, dir_inode: InodeId) {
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
    fn remove_deleted_dir_lease(&mut self, dir_inode: InodeId) {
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
    fn detach_dir_subtree_from_lease(&mut self, start_dir: InodeId, old_root: InodeId) {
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

    fn dir_lease_for(&self, dir_inode: InodeId) -> Option<&DirLeaseState> {
        let &root_dir = self.dir_lease_owner_by_inode.get(&dir_inode)?;
        self.dir_leases.get(&root_dir)
    }

    fn exclusive_file_holder(&self, inode: InodeId) -> Option<JobId> {
        self.file_leases
            .get(&inode)?
            .iter()
            .find_map(|(&job, lease)| (lease.mode == LeaseMode::Exclusive).then_some(job))
    }

    fn conflicting_dir_lease(&self, dir_inode: InodeId, caller: JobId) -> Option<(InodeId, JobId)> {
        let dl = self.dir_lease_for(dir_inode)?;
        if dl.job_id != caller {
            Some((dl.dir_inode, dl.job_id))
        } else {
            None
        }
    }
}

const MIN_RECALL_HEAP_COMPACT_THRESHOLD: usize = 4096;

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum RecallExpiryTarget {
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
struct RecallExpiryEntry {
    deadline_ms: u64,
    volume_id: VolumeId,
    target: RecallExpiryTarget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PauseState {
    until_unix_ms: u64,
    announced_epoch: PlacementEpoch,
}

#[derive(Clone, Default)]
struct ServiceState {
    last_applied_index: u64,
    next_session_id: SessionId,
    volumes: BTreeMap<VolumeId, VolumeState>,
    active_sessions: BTreeMap<(VolumeId, JobId), SessionState>,
    session_to_key: BTreeMap<SessionId, (VolumeId, JobId)>,
    fenced_sessions: BTreeSet<SessionId>,
    pauses: BTreeMap<JobId, PauseState>,
    leader_grace_until_ms: u64,
    /// Recall-only min-heap keyed by conservative lower-bound deadline (`deadline_ms <= effective_deadline`).
    /// Keeps `tick_timeouts_locked()` O(1) on the uncontended RPC hot path (empty heap) and O(k log R)
    /// when `k` recalls expire, without touching non-recalled leases.
    recall_heap: BinaryHeap<Reverse<RecallExpiryEntry>>,
    recall_heap_compact_at: usize,
    /// Monotonic counter (starting at 1) bumped whenever any volume's committed tree root,
    /// retained snapshot root, or unflushed tail blob set changes. Included in
    /// `VolumeResponse::AllGcRoots` so multi-page GC root walks detect concurrent root-set
    /// mutations and retry or fail closed instead of observing torn pages.
    root_set_epoch: u64,
}

impl ServiceState {
    fn new() -> Self {
        Self {
            next_session_id: 1,
            recall_heap_compact_at: MIN_RECALL_HEAP_COMPACT_THRESHOLD,
            root_set_epoch: 1,
            ..Self::default()
        }
    }

    fn bump_root_set_epoch(&mut self) {
        self.root_set_epoch = self.root_set_epoch.saturating_add(1);
    }

    fn schedule_recall_expiry(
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
    fn reschedule_job_recalls(&mut self, job_id: JobId, min_silence_deadline_ms: Option<u64>) {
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

    fn compact_recall_heap(&mut self) {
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
    fn pending_recalls(&self, volume_id: VolumeId, job_id: JobId) -> Vec<RecallNotice> {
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

    fn resolve_session(&self, session_id: SessionId) -> Result<(VolumeId, JobId), VolumeError> {
        if self.fenced_sessions.contains(&session_id) {
            return Err(VolumeError::StaleSession(session_id));
        }
        self.session_to_key
            .get(&session_id)
            .copied()
            .ok_or(VolumeError::StaleSession(session_id))
    }
}

// ---------------------------------------------------------------------------
// Deterministic WAL LogCommand representation
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ResolvedImportFile {
    rel_path: Vec<String>,
    size: u64,
    mtime_unix_ms: u64,
    extents: Vec<ExtentDelta>,
}

#[derive(Clone, Debug)]
struct MaterializedLiveExtent {
    volume_id: VolumeId,
    inode: InodeId,
    file_offset: u64,
    new_backing: ExtentBacking,
}

#[derive(Clone, Debug)]
enum LogCommand {
    CreateVolume {
        volume_id: VolumeId,
        config: VolumeConfig,
        initial_root_blob: BlobId,
        created_unix_ms: u64,
    },
    OpenSession {
        volume_id: VolumeId,
        tenant_id: TenantId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        client_instance: u64,
        now_unix_ms: u64,
        resumed_recall_deadline_ms: u64,
        held_leases: Vec<HeldLease>,
    },
    SessionOp {
        session_id: SessionId,
        seq: u64,
        now_unix_ms: u64,
        recall_deadline_ms: u64,
        max_session_dedup_entries: u32,
        request: VolumeRequest,
    },
    AnnouncePause {
        job_id: JobId,
        until_unix_ms: u64,
        announced_epoch: PlacementEpoch,
    },
    IssueFileRecall {
        volume_id: VolumeId,
        inode: InodeId,
        targets: Vec<JobId>,
        reason: RecallReason,
        issued_at_ms: u64,
        silence_deadline_ms: u64,
    },
    IssueDirRecall {
        volume_id: VolumeId,
        dir_inode: InodeId,
        reason: RecallReason,
        issued_at_ms: u64,
        silence_deadline_ms: u64,
    },
    StartQuiesce {
        volume_id: VolumeId,
        issued_at_ms: u64,
        silence_deadline_ms: u64,
    },
    CommitSnapshot {
        volume_id: VolumeId,
        snapshot_id: SnapshotId,
        root_blob: BlobId,
        log_index: u64,
        created_unix_ms: u64,
    },
    RootFlushed {
        volume_id: VolumeId,
        root_blob: BlobId,
        log_index: u64,
    },
    RevokeFileLease {
        volume_id: VolumeId,
        inode: InodeId,
        job_id: JobId,
        epoch: LeaseEpoch,
    },
    RevokeDirLease {
        volume_id: VolumeId,
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
    },
    LeaderChange {
        new_term: LeaderTerm,
        grace_until_ms: u64,
    },
    ApplyImport {
        volume_id: VolumeId,
        target_dir: InodeId,
        now_unix_ms: u64,
        files: Vec<ResolvedImportFile>,
    },
    ExportMaterialized {
        rewritten_snapshots: Vec<(VolumeId, SnapshotId, BlobId)>,
        materialized_extents: Vec<MaterializedLiveExtent>,
    },
    PruneExpiredPauses {
        now_unix_ms: u64,
    },
}

impl LogCommand {
    fn encode(&self) -> Result<Vec<u8>, VolumeError> {
        let mut w = BinWriter::new();
        w.put_u16(LOG_CMD_VERSION);
        match self {
            Self::CreateVolume {
                volume_id,
                config,
                initial_root_blob,
                created_unix_ms,
            } => {
                w.put_u8(1);
                w.put_u64(*volume_id);
                encode_volume_config(&mut w, config);
                w.put_blob_id(initial_root_blob);
                w.put_u64(*created_unix_ms);
            }
            Self::OpenSession {
                volume_id,
                tenant_id,
                job_id,
                placement_epoch,
                client_instance,
                now_unix_ms,
                resumed_recall_deadline_ms,
                held_leases,
            } => {
                w.put_u8(2);
                w.put_u64(*volume_id);
                w.put_u64(*tenant_id);
                w.put_job_id(*job_id);
                w.put_u64(placement_epoch.0);
                w.put_u64(*client_instance);
                w.put_u64(*now_unix_ms);
                w.put_u64(*resumed_recall_deadline_ms);
                w.put_len(held_leases.len())?;
                for l in held_leases {
                    encode_held_lease(&mut w, l);
                }
            }
            Self::SessionOp {
                session_id,
                seq,
                now_unix_ms,
                recall_deadline_ms,
                max_session_dedup_entries,
                request,
            } => {
                w.put_u8(3);
                w.put_u64(*session_id);
                w.put_u64(*seq);
                w.put_u64(*now_unix_ms);
                w.put_u64(*recall_deadline_ms);
                w.put_u32(*max_session_dedup_entries);
                encode_request(&mut w, request)?;
            }
            Self::AnnouncePause {
                job_id,
                until_unix_ms,
                announced_epoch,
            } => {
                w.put_u8(4);
                w.put_job_id(*job_id);
                w.put_u64(*until_unix_ms);
                w.put_u64(announced_epoch.0);
            }
            Self::IssueFileRecall {
                volume_id,
                inode,
                targets,
                reason,
                issued_at_ms,
                silence_deadline_ms,
            } => {
                w.put_u8(5);
                w.put_u64(*volume_id);
                w.put_u64(*inode);
                w.put_len(targets.len())?;
                for &j in targets {
                    w.put_job_id(j);
                }
                w.put_u8(*reason as u8);
                w.put_u64(*issued_at_ms);
                w.put_u64(*silence_deadline_ms);
            }
            Self::IssueDirRecall {
                volume_id,
                dir_inode,
                reason,
                issued_at_ms,
                silence_deadline_ms,
            } => {
                w.put_u8(6);
                w.put_u64(*volume_id);
                w.put_u64(*dir_inode);
                w.put_u8(*reason as u8);
                w.put_u64(*issued_at_ms);
                w.put_u64(*silence_deadline_ms);
            }
            Self::StartQuiesce {
                volume_id,
                issued_at_ms,
                silence_deadline_ms,
            } => {
                w.put_u8(7);
                w.put_u64(*volume_id);
                w.put_u64(*issued_at_ms);
                w.put_u64(*silence_deadline_ms);
            }
            Self::CommitSnapshot {
                volume_id,
                snapshot_id,
                root_blob,
                log_index,
                created_unix_ms,
            } => {
                w.put_u8(8);
                w.put_u64(*volume_id);
                w.put_u64(*snapshot_id);
                w.put_blob_id(root_blob);
                w.put_u64(*log_index);
                w.put_u64(*created_unix_ms);
            }
            Self::RootFlushed {
                volume_id,
                root_blob,
                log_index,
            } => {
                w.put_u8(9);
                w.put_u64(*volume_id);
                w.put_blob_id(root_blob);
                w.put_u64(*log_index);
            }
            Self::RevokeFileLease {
                volume_id,
                inode,
                job_id,
                epoch,
            } => {
                w.put_u8(10);
                w.put_u64(*volume_id);
                w.put_u64(*inode);
                w.put_job_id(*job_id);
                w.put_u64(*epoch);
            }
            Self::RevokeDirLease {
                volume_id,
                dir_inode,
                epoch,
            } => {
                w.put_u8(11);
                w.put_u64(*volume_id);
                w.put_u64(*dir_inode);
                w.put_u64(*epoch);
            }
            Self::LeaderChange {
                new_term,
                grace_until_ms,
            } => {
                w.put_u8(12);
                w.put_u64(new_term.0);
                w.put_u64(*grace_until_ms);
            }
            Self::ApplyImport {
                volume_id,
                target_dir,
                now_unix_ms,
                files,
            } => {
                w.put_u8(13);
                w.put_u64(*volume_id);
                w.put_u64(*target_dir);
                w.put_u64(*now_unix_ms);
                w.put_len(files.len())?;
                for f in files {
                    w.put_len(f.rel_path.len())?;
                    for seg in &f.rel_path {
                        w.put_str(seg)?;
                    }
                    w.put_u64(f.size);
                    w.put_u64(f.mtime_unix_ms);
                    w.put_len(f.extents.len())?;
                    for d in &f.extents {
                        encode_extent_delta(&mut w, d)?;
                    }
                }
            }
            Self::ExportMaterialized {
                rewritten_snapshots,
                materialized_extents,
            } => {
                w.put_u8(14);
                w.put_len(rewritten_snapshots.len())?;
                for &(vid, sid, blob) in rewritten_snapshots {
                    w.put_u64(vid);
                    w.put_u64(sid);
                    w.put_blob_id(&blob);
                }
                w.put_len(materialized_extents.len())?;
                for m in materialized_extents {
                    w.put_u64(m.volume_id);
                    w.put_u64(m.inode);
                    w.put_u64(m.file_offset);
                    encode_extent_backing(&mut w, &m.new_backing)?;
                }
            }
            Self::PruneExpiredPauses { now_unix_ms } => {
                w.put_u8(15);
                w.put_u64(*now_unix_ms);
            }
        }
        Ok(w.into_vec())
    }

    fn decode(bytes: &[u8]) -> Result<Self, VolumeError> {
        let mut r = BinReader::new(bytes);
        let version = r.get_u16()?;
        if version != LOG_CMD_VERSION {
            return Err(VolumeError::Wire(WireError::UnsupportedVersion(version)));
        }
        let cmd = match r.get_u8()? {
            1 => Self::CreateVolume {
                volume_id: r.get_u64()?,
                config: decode_volume_config(&mut r)?,
                initial_root_blob: r.get_blob_id()?,
                created_unix_ms: r.get_u64()?,
            },
            2 => {
                let volume_id = r.get_u64()?;
                let tenant_id = r.get_u64()?;
                let job_id = r.get_job_id()?;
                let placement_epoch = PlacementEpoch(r.get_u64()?);
                let client_instance = r.get_u64()?;
                let now_unix_ms = r.get_u64()?;
                let resumed_recall_deadline_ms = r.get_u64()?;
                let n = r.get_len(17)?;
                let mut held_leases = Vec::with_capacity(n);
                for _ in 0..n {
                    held_leases.push(decode_held_lease(&mut r)?);
                }
                Self::OpenSession {
                    volume_id,
                    tenant_id,
                    job_id,
                    placement_epoch,
                    client_instance,
                    now_unix_ms,
                    resumed_recall_deadline_ms,
                    held_leases,
                }
            }
            3 => Self::SessionOp {
                session_id: r.get_u64()?,
                seq: r.get_u64()?,
                now_unix_ms: r.get_u64()?,
                recall_deadline_ms: r.get_u64()?,
                max_session_dedup_entries: r.get_u32()?,
                request: decode_request(&mut r)?,
            },
            4 => Self::AnnouncePause {
                job_id: r.get_job_id()?,
                until_unix_ms: r.get_u64()?,
                announced_epoch: PlacementEpoch(r.get_u64()?),
            },
            5 => {
                let volume_id = r.get_u64()?;
                let inode = r.get_u64()?;
                let n = r.get_len(10)?;
                let mut targets = Vec::with_capacity(n);
                for _ in 0..n {
                    targets.push(r.get_job_id()?);
                }
                let reason = RecallReason::from_u8(r.get_u8()?)?;
                let issued_at_ms = r.get_u64()?;
                let silence_deadline_ms = r.get_u64()?;
                Self::IssueFileRecall {
                    volume_id,
                    inode,
                    targets,
                    reason,
                    issued_at_ms,
                    silence_deadline_ms,
                }
            }
            6 => Self::IssueDirRecall {
                volume_id: r.get_u64()?,
                dir_inode: r.get_u64()?,
                reason: RecallReason::from_u8(r.get_u8()?)?,
                issued_at_ms: r.get_u64()?,
                silence_deadline_ms: r.get_u64()?,
            },
            7 => Self::StartQuiesce {
                volume_id: r.get_u64()?,
                issued_at_ms: r.get_u64()?,
                silence_deadline_ms: r.get_u64()?,
            },
            8 => Self::CommitSnapshot {
                volume_id: r.get_u64()?,
                snapshot_id: r.get_u64()?,
                root_blob: r.get_blob_id()?,
                log_index: r.get_u64()?,
                created_unix_ms: r.get_u64()?,
            },
            9 => Self::RootFlushed {
                volume_id: r.get_u64()?,
                root_blob: r.get_blob_id()?,
                log_index: r.get_u64()?,
            },
            10 => Self::RevokeFileLease {
                volume_id: r.get_u64()?,
                inode: r.get_u64()?,
                job_id: r.get_job_id()?,
                epoch: r.get_u64()?,
            },
            11 => Self::RevokeDirLease {
                volume_id: r.get_u64()?,
                dir_inode: r.get_u64()?,
                epoch: r.get_u64()?,
            },
            12 => Self::LeaderChange {
                new_term: LeaderTerm(r.get_u64()?),
                grace_until_ms: r.get_u64()?,
            },
            13 => {
                let volume_id = r.get_u64()?;
                let target_dir = r.get_u64()?;
                let now_unix_ms = r.get_u64()?;
                let nf = r.get_len(24)?;
                let mut files = Vec::with_capacity(nf);
                for _ in 0..nf {
                    let np = r.get_len(4)?;
                    let mut rel_path = Vec::with_capacity(np);
                    for _ in 0..np {
                        rel_path.push(r.get_string()?);
                    }
                    let size = r.get_u64()?;
                    let mtime_unix_ms = r.get_u64()?;
                    let ne = r.get_len(17)?;
                    let mut extents = Vec::with_capacity(ne);
                    for _ in 0..ne {
                        extents.push(decode_extent_delta(&mut r)?);
                    }
                    files.push(ResolvedImportFile {
                        rel_path,
                        size,
                        mtime_unix_ms,
                        extents,
                    });
                }
                Self::ApplyImport {
                    volume_id,
                    target_dir,
                    now_unix_ms,
                    files,
                }
            }
            14 => {
                let ns = r.get_len(16 + BlobId::WIRE_LEN)?;
                let mut rewritten_snapshots = Vec::with_capacity(ns);
                for _ in 0..ns {
                    rewritten_snapshots.push((r.get_u64()?, r.get_u64()?, r.get_blob_id()?));
                }
                let ne = r.get_len(25)?;
                let mut materialized_extents = Vec::with_capacity(ne);
                for _ in 0..ne {
                    materialized_extents.push(MaterializedLiveExtent {
                        volume_id: r.get_u64()?,
                        inode: r.get_u64()?,
                        file_offset: r.get_u64()?,
                        new_backing: decode_extent_backing(&mut r)?,
                    });
                }
                Self::ExportMaterialized {
                    rewritten_snapshots,
                    materialized_extents,
                }
            }
            15 => Self::PruneExpiredPauses {
                now_unix_ms: r.get_u64()?,
            },
            other => {
                return Err(VolumeError::Wire(WireError::InvalidDiscriminant {
                    field: "log_command",
                    value: u64::from(other),
                }));
            }
        };
        r.finish()?;
        Ok(cmd)
    }
}

// ---------------------------------------------------------------------------
// POSIX advisory byte-range lock interval arithmetic
// ---------------------------------------------------------------------------

fn lock_range_inclusive(start: u64, len: u64) -> (u64, u64) {
    if len == 0 {
        (start, u64::MAX)
    } else {
        (start, start.saturating_add(len - 1))
    }
}

fn intervals_overlap(a_lo: u64, a_hi: u64, b_lo: u64, b_hi: u64) -> bool {
    a_lo <= b_hi && b_lo <= a_hi
}

fn has_lock_conflict(
    inode_locks: &BTreeMap<(JobId, u64), Vec<LockedInterval>>,
    requester: (JobId, u64),
    kind: LockKind,
    lo: u64,
    hi: u64,
) -> bool {
    if kind == LockKind::Unlock {
        return false;
    }
    for (&owner, intervals) in inode_locks {
        if owner == requester {
            continue;
        }
        for iv in intervals {
            if !intervals_overlap(lo, hi, iv.lo, iv.hi) {
                continue;
            }
            match (kind, iv.kind) {
                (LockKind::Shared, LockKind::Shared) => {}
                _ => return true,
            }
        }
    }
    false
}

/// Apply `LockKind::{Shared, Exclusive, Unlock}` over inclusive `[lo, hi]` for one owner,
/// splitting overlapping locks cleanly and coalescing adjacent/overlapping locks of the same kind.
fn apply_owner_lock(intervals: &mut Vec<LockedInterval>, kind: LockKind, lo: u64, hi: u64) {
    let mut updated = Vec::with_capacity(intervals.len() + 2);
    for iv in intervals.drain(..) {
        if !intervals_overlap(iv.lo, iv.hi, lo, hi) {
            updated.push(iv);
            continue;
        }
        if iv.lo < lo {
            updated.push(LockedInterval {
                kind: iv.kind,
                lo: iv.lo,
                hi: lo - 1,
            });
        }
        if iv.hi > hi {
            updated.push(LockedInterval {
                kind: iv.kind,
                lo: hi + 1,
                hi: iv.hi,
            });
        }
    }

    if kind != LockKind::Unlock {
        updated.push(LockedInterval { kind, lo, hi });
    }

    updated.sort_by_key(|iv| (iv.lo, iv.hi));

    // Coalesce adjacent or overlapping intervals of identical LockKind.
    let mut merged: Vec<LockedInterval> = Vec::with_capacity(updated.len());
    for iv in updated {
        if let Some(last) = merged.last_mut()
            && last.kind == iv.kind
            && (iv.lo <= last.hi || (last.hi < u64::MAX && last.hi + 1 == iv.lo))
        {
            last.hi = last.hi.max(iv.hi);
            continue;
        }
        merged.push(iv);
    }

    *intervals = merged;
}

// ---------------------------------------------------------------------------
// Filename, extent, and backing helpers
// ---------------------------------------------------------------------------

fn validate_name(name: &str) -> Result<(), VolumeError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(VolumeError::InvalidArgument(format!(
            "invalid filename: {name:?}"
        )));
    }
    Ok(())
}

fn validate_extent_delta(delta: &ExtentDelta) -> Result<(), VolumeError> {
    if !delta.file_offset.is_multiple_of(EXTENT_ALIGN) {
        return Err(VolumeError::InvalidArgument(format!(
            "extent file_offset {} is not {EXTENT_ALIGN}-byte aligned",
            delta.file_offset
        )));
    }
    if delta.len == 0 {
        return Err(VolumeError::InvalidArgument(
            "extent delta len must be > 0".into(),
        ));
    }
    if delta.backing.byte_len() != delta.len {
        return Err(VolumeError::InvalidArgument(format!(
            "extent delta len {} does not match backing len {}",
            delta.len,
            delta.backing.byte_len()
        )));
    }
    if delta.file_offset.checked_add(delta.len).is_none() {
        return Err(VolumeError::InvalidArgument(
            "extent file_offset + len overflow".into(),
        ));
    }
    Ok(())
}

fn slice_backing(
    backing: &ExtentBacking,
    rel_offset: u64,
    new_len: u64,
) -> Result<ExtentBacking, VolumeError> {
    match backing {
        ExtentBacking::Blob(slice) => {
            let off_u32 = u32::try_from(rel_offset)
                .ok()
                .and_then(|r| slice.offset.checked_add(r))
                .ok_or_else(|| VolumeError::InvalidArgument("blob slice offset overflow".into()))?;
            let len_u32 = u32::try_from(new_len).map_err(|_| {
                VolumeError::InvalidArgument("blob slice length exceeds u32".into())
            })?;
            Ok(ExtentBacking::Blob(BlobSlice {
                blob_id: slice.blob_id,
                offset: off_u32,
                len: len_u32,
            }))
        }
        ExtentBacking::External(ext) => {
            let new_off = ext.offset.checked_add(rel_offset).ok_or_else(|| {
                VolumeError::InvalidArgument("external extent offset overflow".into())
            })?;
            Ok(ExtentBacking::External(ExternalExtentRef {
                grant_id: ext.grant_id,
                bucket: ext.bucket.clone(),
                key: ext.key.clone(),
                pin: ext.pin.clone(),
                offset: new_off,
                len: new_len,
            }))
        }
    }
}

fn extent_version_at(extents: &BTreeMap<u64, Extent>, offset: u64) -> u64 {
    if let Some((_, ext)) = extents.range(..=offset).next_back()
        && offset < ext.file_offset.saturating_add(ext.len)
    {
        return ext.version;
    }
    0
}

fn apply_extent_delta(
    extents: &mut BTreeMap<u64, Extent>,
    delta: ExtentDelta,
) -> Result<(u64, u64), VolumeError> {
    validate_extent_delta(&delta)?;
    let d_start = delta.file_offset;
    let d_end = d_start + delta.len;

    let overlapping_keys: Vec<u64> = extents
        .iter()
        .filter(|(_, e)| e.file_offset < d_end && e.file_offset + e.len > d_start)
        .map(|(&k, _)| k)
        .collect();

    // Pre-validate that no right-hand split falls on an unaligned offset.
    for &k in &overlapping_keys {
        let e = &extents[&k];
        if e.file_offset + e.len > d_end && !d_end.is_multiple_of(EXTENT_ALIGN) {
            return Err(VolumeError::InvalidArgument(format!(
                "non-4KiB-aligned delta end {d_end} cannot split existing extent [{}, {})",
                e.file_offset,
                e.file_offset + e.len
            )));
        }
    }

    let mut max_prev_version = 0u64;
    let mut reinserts = Vec::new();
    for k in overlapping_keys {
        let e = extents.remove(&k).expect("key collected from map");
        max_prev_version = max_prev_version.max(e.version);
        let e_start = e.file_offset;
        let e_end = e_start + e.len;

        if e_start < d_start {
            let left_len = d_start - e_start;
            let left_backing = slice_backing(&e.backing, 0, left_len)?;
            reinserts.push(Extent {
                file_offset: e_start,
                len: left_len,
                backing: left_backing,
                version: e.version,
            });
        }
        if e_end > d_end {
            let right_rel = d_end - e_start;
            let right_len = e_end - d_end;
            let right_backing = slice_backing(&e.backing, right_rel, right_len)?;
            reinserts.push(Extent {
                file_offset: d_end,
                len: right_len,
                backing: right_backing,
                version: e.version,
            });
        }
    }

    for r in reinserts {
        extents.insert(r.file_offset, r);
    }

    let new_version = max_prev_version.saturating_add(1);
    extents.insert(
        d_start,
        Extent {
            file_offset: d_start,
            len: delta.len,
            backing: delta.backing,
            version: new_version,
        },
    );
    Ok((d_start, new_version))
}

fn truncate_extents(extents: &mut BTreeMap<u64, Extent>, new_size: u64) -> Result<(), VolumeError> {
    let to_remove: Vec<u64> = extents.range(new_size..).map(|(&k, _)| k).collect();
    for k in to_remove {
        extents.remove(&k);
    }
    if let Some((&k, ext)) = extents.range(..new_size).next_back()
        && k + ext.len > new_size
    {
        let trimmed_len = new_size - k;
        let trimmed_backing = slice_backing(&ext.backing, 0, trimmed_len)?;
        let new_ver = ext.version.saturating_add(1);
        let entry = extents.get_mut(&k).expect("key exists");
        entry.len = trimmed_len;
        entry.backing = trimmed_backing;
        entry.version = new_ver;
    }
    Ok(())
}

fn effective_recall_deadline(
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

fn read_inode_bytes(
    store: &dyn BlobStore,
    external_store: Option<&dyn ExternalObjectStore>,
    node: &TreeInode,
) -> Result<Vec<u8>, VolumeError> {
    if node.attr.kind != FileKind::Regular {
        return Err(VolumeError::IsDir(node.attr.inode));
    }
    let size = usize::try_from(node.attr.size)
        .map_err(|_| VolumeError::InvalidArgument("file size exceeds platform usize".into()))?;
    let mut out = vec![0u8; size];
    for ext in node.extents.values() {
        if ext.file_offset >= node.attr.size {
            continue;
        }
        let copy_len = ext.len.min(node.attr.size - ext.file_offset) as usize;
        if copy_len == 0 {
            continue;
        }
        let bytes = match &ext.backing {
            ExtentBacking::Blob(slice) => {
                store.get_range(&slice.blob_id, u64::from(slice.offset), copy_len)?
            }
            ExtentBacking::External(ext_ref) => {
                let Some(ext_store) = external_store else {
                    return Err(VolumeError::ExternalStore(
                        "external object store not configured for external extent read".into(),
                    ));
                };
                ext_store.get_range_pinned(
                    &ext_ref.bucket,
                    &ext_ref.key,
                    &ext_ref.pin,
                    ext_ref.offset,
                    copy_len as u64,
                )?
            }
        };
        let dst_start = ext.file_offset as usize;
        out[dst_start..dst_start + copy_len].copy_from_slice(&bytes);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// VolumeService
// ---------------------------------------------------------------------------

/// Replicated per-volume metadata service.
pub struct VolumeService {
    store: Arc<dyn BlobStore>,
    log: Arc<dyn VolumeLog>,
    clock: Arc<dyn Clock>,
    external_store: Option<Arc<dyn ExternalObjectStore>>,
    config: VolumeServiceConfig,
    state: Mutex<ServiceState>,
    condvar: Condvar,
    last_synced_log_index: AtomicU64,
    last_synced_term: AtomicU64,
}

impl VolumeService {
    /// Open (or recover via state-machine snapshot + WAL tail replay) a [`VolumeService`].
    pub fn open(
        store: Arc<dyn BlobStore>,
        log: Arc<dyn VolumeLog>,
        clock: Arc<dyn Clock>,
        external_store: Option<Arc<dyn ExternalObjectStore>>,
        config: VolumeServiceConfig,
    ) -> Result<Self, VolumeError> {
        if let Some(msg) = log.fatal_error() {
            return Err(VolumeError::CorruptLog(msg));
        }
        let state = load_service_state_from_log(&*store, &*log)?;
        if let Some(msg) = log.fatal_error() {
            return Err(VolumeError::CorruptLog(msg));
        }
        let initial_applied = state.last_applied_index;
        Ok(Self {
            store,
            log,
            clock,
            external_store,
            config,
            state: Mutex::new(state),
            condvar: Condvar::new(),
            last_synced_log_index: AtomicU64::new(initial_applied),
            last_synced_term: AtomicU64::new(0),
        })
    }

    /// Return any fatal state-machine error reported by the underlying log (such as an
    /// undecodable committed Raft record).
    pub fn fatal_error(&self) -> Option<String> {
        self.log.fatal_error()
    }

    fn check_not_fatal(&self) -> Result<(), VolumeError> {
        if let Some(msg) = self.log.fatal_error() {
            return Err(VolumeError::CorruptLog(msg));
        }
        Ok(())
    }

    /// Return the highest committed log index applied to this [`VolumeService`] instance.
    pub fn last_applied_index(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_applied_index
    }

    /// Catch this [`VolumeService`] up to the latest committed state in its [`VolumeLog`],
    /// restoring from a compacted state-machine snapshot when available and replaying any
    /// trailing log entries. Checks [`VolumeLog::compacted_up_to`] after `replay_from` so a
    /// concurrent compaction cannot silently skip compacted entries. Returns the new
    /// [`Self::last_applied_index`].
    pub fn sync_from_log(&self) -> Result<u64, VolumeError> {
        self.check_not_fatal()?;
        for _attempt in 0..MAX_SNAPSHOT_SYNC_RETRIES {
            self.check_not_fatal()?;
            let current_idx = self.last_applied_index();
            if let Some((snap_idx, snap_bytes)) = self.log.state_snapshot()?
                && snap_idx > current_idx
            {
                let (decoded_idx, _term, mut restored) = decode_service_snapshot(&snap_bytes)?;
                if decoded_idx != snap_idx {
                    return Err(VolumeError::CorruptLog(format!(
                        "volume snapshot applied_index {decoded_idx} != provider index {snap_idx}"
                    )));
                }
                hydrate_cow_trees_from_store(&mut restored, &*self.store)?;
                let tail = self.log.replay_from(snap_idx.saturating_add(1))?;
                let compacted_after = self.log.compacted_up_to();
                self.check_not_fatal()?;
                if compacted_after > snap_idx {
                    // Compaction raced ahead of our snapshot before `replay_from` ran; retry from
                    // a newer snapshot so no entries in `(snap_idx, compacted_up_to]` are skipped.
                    continue;
                }
                for entry in tail {
                    if entry.index <= restored.last_applied_index {
                        continue;
                    }
                    let cmd = LogCommand::decode(&entry.payload)?;
                    apply_log_command(&mut restored, &*self.store, entry.index, cmd, true)?;
                    restored.last_applied_index = entry.index;
                }
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                self.check_not_fatal()?;
                if restored.last_applied_index > guard.last_applied_index {
                    *guard = restored;
                    self.condvar.notify_all();
                }
                self.last_synced_log_index
                    .fetch_max(guard.last_applied_index, Ordering::Release);
                return Ok(guard.last_applied_index);
            }

            let entries = self.log.replay_from(current_idx.saturating_add(1))?;
            let compacted_after = self.log.compacted_up_to();
            self.check_not_fatal()?;
            if compacted_after > current_idx {
                // Log compacted past our local state before `replay_from` ran; loop to pick up
                // a covering snapshot (or fail closed if none exists).
                continue;
            }
            if entries.is_empty() {
                self.check_not_fatal()?;
                return Ok(self.last_applied_index());
            }
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            self.check_not_fatal()?;
            let mut advanced = false;
            for entry in entries {
                if entry.index <= guard.last_applied_index {
                    continue;
                }
                let cmd = LogCommand::decode(&entry.payload)?;
                apply_log_command(&mut guard, &*self.store, entry.index, cmd, true)?;
                guard.last_applied_index = entry.index;
                advanced = true;
            }
            if advanced {
                self.condvar.notify_all();
            }
            self.last_synced_log_index
                .fetch_max(guard.last_applied_index, Ordering::Release);
            self.check_not_fatal()?;
            return Ok(guard.last_applied_index);
        }

        self.check_not_fatal()?;
        let current_idx = self.last_applied_index();
        let compacted = self.log.compacted_up_to();
        Err(VolumeError::CorruptLog(format!(
            "volume log compacted up to {compacted} past local applied_index {current_idx} without a covering state snapshot"
        )))
    }

    /// Convenience constructor using [`SystemClock`], default [`VolumeServiceConfig`], and no
    /// external bucket store.
    pub fn with_system_clock(
        store: Arc<dyn BlobStore>,
        log: Arc<dyn VolumeLog>,
    ) -> Result<Self, VolumeError> {
        Self::open(
            store,
            log,
            Arc::new(SystemClock),
            None,
            VolumeServiceConfig::default(),
        )
    }

    pub fn blob_store(&self) -> &Arc<dyn BlobStore> {
        &self.store
    }

    pub fn log(&self) -> &Arc<dyn VolumeLog> {
        &self.log
    }

    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    pub fn external_store(&self) -> Option<&Arc<dyn ExternalObjectStore>> {
        self.external_store.as_ref()
    }

    pub fn config(&self) -> &VolumeServiceConfig {
        &self.config
    }

    /// Create a new volume with `config` and persist its initial root `VolumeTreeNode`.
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

    /// Open a fenced, deduplicated metadata session for `(volume_id, tenant_id, job_id, placement_epoch)`
    /// with no client instance identity (`client_instance == 0`, so reopening starts an empty dedup table).
    pub fn open_session(
        &self,
        volume_id: VolumeId,
        tenant_id: TenantId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        held_leases: Vec<HeldLease>,
    ) -> Result<(SessionId, LeaderTerm, Vec<HeldLease>), VolumeError> {
        self.open_session_with_instance(
            volume_id,
            tenant_id,
            job_id,
            placement_epoch,
            0,
            held_leases,
        )
    }

    /// Open a fenced, deduplicated metadata session carrying an explicit `client_instance`.
    /// Reopening with the same non-zero `client_instance` and `placement_epoch` retains the
    /// session's applied-sequence deduplication table.
    pub fn open_session_with_instance(
        &self,
        volume_id: VolumeId,
        tenant_id: TenantId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        client_instance: u64,
        held_leases: Vec<HeldLease>,
    ) -> Result<(SessionId, LeaderTerm, Vec<HeldLease>), VolumeError> {
        match self.execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::OpenSession {
                volume_id,
                tenant_id,
                job_id,
                placement_epoch,
                client_instance,
                held_leases,
            },
        })? {
            VolumeResponse::SessionOpened {
                session_id,
                leader_term,
                revoked_leases,
            } => Ok((session_id, leader_term, revoked_leases)),
            other => Err(VolumeError::InvalidArgument(format!(
                "unexpected response to OpenSession: {other:?}"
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

    /// Return the currently recorded pause `(until_unix_ms, announced_epoch)` for `job_id`, if any.
    pub fn pause_entry(&self, job_id: JobId) -> Option<(u64, PlacementEpoch)> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .pauses
            .get(&job_id)
            .map(|p| (p.until_unix_ms, p.announced_epoch))
    }

    /// Return the number of pause entries currently held in the state machine.
    pub fn pause_count(&self) -> usize {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.pauses.len()
    }

    /// Return the pending recall's `silence_deadline_ms` for `(volume_id, inode, job_id)`, if any.
    pub fn file_recall_silence_deadline(
        &self,
        volume_id: VolumeId,
        inode: InodeId,
        job_id: JobId,
    ) -> Option<u64> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .volumes
            .get(&volume_id)
            .and_then(|v| v.file_leases.get(&inode))
            .and_then(|holders| holders.get(&job_id))
            .and_then(|l| l.recall.as_ref())
            .map(|r| r.silence_deadline_ms)
    }

    fn tick_timeouts_locked(&self, state: &mut ServiceState) -> Result<usize, VolumeError> {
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

    /// Confirm leadership (when backed by a replicated [`VolumeLog`]) and ensure this service's
    /// in-memory state has caught up to all committed entries from previous terms/leaders.
    ///
    /// Always checks [`VolumeLog::ensure_leader_committed_index`] (lock-free leader lease
    /// fast-path when `lease_reads` is enabled, else linearizable quorum `ReadIndex`) so neither
    /// read-only RPCs nor non-appending mutating paths (idempotency cache hits, pre-flight
    /// validation errors, pending recalls) can serve stale responses from a partitioned leader.
    fn ensure_leader_synced(&self) -> Result<(), VolumeError> {
        self.check_not_fatal()?;
        if self.log.leader_status_hint().is_none() {
            return Ok(());
        }
        let term_before = self.log.leader_term().0;
        let required_idx = self.log.ensure_leader_committed_index()?;
        let term_after = self.log.leader_term().0;
        if required_idx > self.last_synced_log_index.load(Ordering::Acquire)
            || term_after != self.last_synced_term.load(Ordering::Acquire)
        {
            let synced = self.sync_from_log()?;
            self.last_synced_log_index
                .fetch_max(synced.max(required_idx), Ordering::Release);
            if term_before == term_after
                && term_after != 0
                && self
                    .log
                    .leader_status_hint()
                    .is_some_and(|(l, t, _)| l && t.0 == term_after)
            {
                self.last_synced_term.store(term_after, Ordering::Release);
            }
        }
        self.check_not_fatal()?;
        Ok(())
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

    /// Return all garbage-collection roots (`committed_root` + historical snapshots + unflushed
    /// tail blobs) for `volume_id` (`B:F13`).
    pub fn gc_roots(&self, volume_id: VolumeId) -> Result<VolumeGcRoots, VolumeError> {
        match self.execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::QueryGcRoots { volume_id },
        })? {
            VolumeResponse::GcRoots(roots) => Ok(roots),
            other => Err(VolumeError::InvalidArgument(format!(
                "unexpected response to QueryGcRoots: {other:?}"
            ))),
        }
    }

    /// Return the current monotonic `root_set_epoch` (starting at 1) bumped whenever any
    /// volume's committed tree root, snapshot root, or unflushed tail blob set changes.
    ///
    /// Reads local in-memory state without Raft read fencing (call [`Self::sync_from_log`] first
    /// on replicated nodes if linearizability is required).
    pub fn root_set_epoch(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .root_set_epoch
    }

    /// Return one sorted, deduplicated page of all live garbage-collection root [`BlobId`]s
    /// across every volume hosted by this service (`committed_root` + retained snapshots +
    /// unflushed tail blobs), strictly greater than `cursor` and bounded by `limit`
    /// (`1..=MAX_GC_ROOTS_PAGE`), along with `has_more`.
    pub fn all_gc_roots_page(
        &self,
        cursor: Option<BlobId>,
        limit: u32,
    ) -> Result<(Vec<BlobId>, bool), VolumeError> {
        match self.execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::QueryAllGcRoots { cursor, limit },
        })? {
            VolumeResponse::AllGcRoots {
                roots,
                has_more,
                root_set_epoch: _,
            } => Ok((roots, has_more)),
            other => Err(VolumeError::InvalidArgument(format!(
                "unexpected response to QueryAllGcRoots: {other:?}"
            ))),
        }
    }

    /// Return pending [`RecallNotice`] events for every lease of `(volume_id, job_id)` with a
    /// pending recall from local in-memory state (idempotent; no Raft read fencing; use
    /// [`Self::execute`] with [`VolumeRequest::PollRecalls`] for linearizable replicated reads).
    pub fn poll_recalls(&self, volume_id: VolumeId, job_id: JobId) -> Vec<RecallNotice> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending_recalls(volume_id, job_id)
    }

    /// Return the current committed root [`BlobId`] for retained snapshot `snapshot_id` from local
    /// in-memory state (no Raft read fencing; call [`Self::sync_from_log`] first on replicated
    /// nodes if linearizability is required).
    pub fn snapshot_root(
        &self,
        volume_id: VolumeId,
        snapshot_id: SnapshotId,
    ) -> Result<BlobId, VolumeError> {
        self.check_not_fatal()?;
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let vol = guard
            .volumes
            .get(&volume_id)
            .ok_or(VolumeError::NoSuchVolume(volume_id))?;
        let root = vol
            .snapshots
            .iter()
            .find(|s| s.snapshot_id == snapshot_id)
            .map(|s| s.root_blob)
            .ok_or_else(|| VolumeError::NotFound(format!("snapshot {snapshot_id}")))?;
        self.check_not_fatal()?;
        Ok(root)
    }

    /// Read full logical bytes of regular file `inode` from `volume_id` using local in-memory
    /// state (no Raft read fencing; call [`Self::sync_from_log`] first on replicated nodes if
    /// linearizability is required).
    pub fn read_file_bytes(
        &self,
        volume_id: VolumeId,
        inode: InodeId,
    ) -> Result<Vec<u8>, VolumeError> {
        self.check_not_fatal()?;
        let node = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let vol = guard
                .volumes
                .get(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            vol.inodes
                .get(&inode)
                .cloned()
                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?
        };
        let bytes = read_inode_bytes(&*self.store, self.external_store.as_deref(), &node)?;
        self.check_not_fatal()?;
        Ok(bytes)
    }

    /// Read full logical bytes of regular file `inode` from an immutable snapshot `root_blob`.
    pub fn read_snapshot_file_bytes(
        &self,
        root_blob: BlobId,
        inode: InodeId,
    ) -> Result<Vec<u8>, VolumeError> {
        let (snap, _) = VolumeTreeSnapshot::load(&*self.store, root_blob)?;
        let node = snap
            .inodes
            .get(&inode)
            .ok_or_else(|| VolumeError::NotFound(format!("snapshot inode {inode}")))?;
        read_inode_bytes(&*self.store, self.external_store.as_deref(), node)
    }

    /// Inspect all advisory byte-range locks currently held on `(volume_id, inode)` from local
    /// in-memory state (no Raft read fencing; call [`Self::sync_from_log`] first on replicated
    /// nodes if linearizability is required).
    pub fn list_locks(
        &self,
        volume_id: VolumeId,
        inode: InodeId,
    ) -> Result<Vec<(JobId, ByteRangeLock)>, VolumeError> {
        self.check_not_fatal()?;
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let vol = guard
            .volumes
            .get(&volume_id)
            .ok_or(VolumeError::NoSuchVolume(volume_id))?;
        let mut out = Vec::new();
        if let Some(inode_locks) = vol.locks.get(&inode) {
            for (&(job_id, owner), intervals) in inode_locks {
                for iv in intervals {
                    let len = if iv.hi == u64::MAX {
                        0
                    } else {
                        iv.hi - iv.lo + 1
                    };
                    out.push((
                        job_id,
                        ByteRangeLock {
                            owner,
                            kind: iv.kind,
                            start: iv.lo,
                            len,
                        },
                    ));
                }
            }
        }
        self.check_not_fatal()?;
        Ok(out)
    }

    /// Execute a single wire-protocol [`VolumeRequestEnvelope`] against the replicated state machine.
    pub fn execute(&self, env: VolumeRequestEnvelope) -> Result<VolumeResponse, VolumeError> {
        self.ensure_leader_synced()?;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.check_not_fatal()?;
        let _ = self.tick_timeouts_locked(&mut guard)?;

        let result = match env.request {
            VolumeRequest::CreateVolume { volume_id, config } => {
                self.handle_create_volume(&mut guard, volume_id, config)
            }
            VolumeRequest::GetVolumeInfo { volume_id } => {
                let vol = guard
                    .volumes
                    .get(&volume_id)
                    .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                Ok(VolumeResponse::VolumeInfo {
                    volume_id,
                    config: vol.config.clone(),
                    committed_root: vol.cow_tree.committed_root,
                    log_index: guard.last_applied_index,
                    used_bytes: vol.used_bytes,
                    used_inodes: vol.used_inodes,
                    snapshot_count: vol.snapshots.len() as u64,
                })
            }
            VolumeRequest::OpenSession {
                volume_id,
                tenant_id,
                job_id,
                placement_epoch,
                client_instance,
                held_leases,
            } => self.handle_open_session(
                &mut guard,
                volume_id,
                tenant_id,
                job_id,
                placement_epoch,
                client_instance,
                held_leases,
            ),
            VolumeRequest::AnnouncePause {
                job_id,
                until_unix_ms,
            } => {
                let announced_epoch = if env.session_id != 0 {
                    let (sess_vol, sess_job) = guard.resolve_session(env.session_id)?;
                    if sess_job != job_id {
                        return Err(VolumeError::PermissionDenied(format!(
                            "session {} belongs to job {sess_job:?}, not {job_id:?}",
                            env.session_id
                        )));
                    }
                    guard
                        .active_sessions
                        .get(&(sess_vol, sess_job))
                        .map(|s| s.placement_epoch)
                        .unwrap_or(PlacementEpoch(0))
                } else {
                    guard
                        .active_sessions
                        .iter()
                        .filter(|&(&(_, j), _)| j == job_id)
                        .map(|(_, s)| s.placement_epoch)
                        .max()
                        .unwrap_or(PlacementEpoch(0))
                };
                self.append_and_apply_locked(
                    &mut guard,
                    LogCommand::AnnouncePause {
                        job_id,
                        until_unix_ms,
                        announced_epoch,
                    },
                )?;
                Ok(VolumeResponse::Unit)
            }
            VolumeRequest::SnapshotVolume { volume_id, quiesce } => {
                self.handle_snapshot_volume(&mut guard, volume_id, quiesce)
            }
            VolumeRequest::QueryGcRoots { volume_id } => {
                let vol = guard
                    .volumes
                    .get(&volume_id)
                    .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                let mut roots = BTreeSet::new();
                if !vol.cow_tree.committed_root.is_zero() {
                    roots.insert(vol.cow_tree.committed_root);
                }
                for snap in &vol.snapshots {
                    if !snap.root_blob.is_zero() {
                        roots.insert(snap.root_blob);
                    }
                }
                Ok(VolumeResponse::GcRoots(VolumeGcRoots {
                    root_index_blobs: roots.into_iter().collect(),
                    unflushed_tail_blobs: vol.unflushed_tail_blobs.iter().copied().collect(),
                }))
            }
            VolumeRequest::QueryAllGcRoots { cursor, limit } => {
                if limit == 0 || limit > MAX_GC_ROOTS_PAGE {
                    return Err(VolumeError::InvalidArgument(format!(
                        "QueryAllGcRoots limit {limit} out of range 1..={MAX_GC_ROOTS_PAGE}"
                    )));
                }
                let mut all = BTreeSet::new();
                let mut insert_if_after = |id: BlobId| {
                    if id.is_zero() {
                        return;
                    }
                    if let Some(c) = cursor
                        && id <= c
                    {
                        return;
                    }
                    all.insert(id);
                };
                for vol in guard.volumes.values() {
                    insert_if_after(vol.cow_tree.committed_root);
                    for snap in &vol.snapshots {
                        insert_if_after(snap.root_blob);
                    }
                    for &tail_id in &vol.unflushed_tail_blobs {
                        insert_if_after(tail_id);
                    }
                }
                let limit_usize = limit as usize;
                let has_more = all.len() > limit_usize;
                let roots = all.into_iter().take(limit_usize).collect();
                Ok(VolumeResponse::AllGcRoots {
                    roots,
                    has_more,
                    root_set_epoch: guard.root_set_epoch,
                })
            }
            VolumeRequest::PollRecalls { volume_id, job_id } => {
                if env.session_id != 0 {
                    let (sess_vol, sess_job) = guard.resolve_session(env.session_id)?;
                    if sess_vol != volume_id || sess_job != job_id {
                        return Err(VolumeError::PermissionDenied(format!(
                            "session {} belongs to (vol={sess_vol}, job={sess_job:?}), not (vol={volume_id}, job={job_id:?})",
                            env.session_id
                        )));
                    }
                }
                let notices = guard.pending_recalls(volume_id, job_id);
                Ok(VolumeResponse::Recalls { notices })
            }
            VolumeRequest::ImportBucketPrefix {
                volume_id,
                grant_id,
                bucket,
                prefix,
                target_dir,
                objects,
                eager,
            } => self.handle_import_bucket_prefix(
                &mut guard, volume_id, grant_id, bucket, prefix, target_dir, objects, eager,
            ),
            VolumeRequest::ExportBucketPrefix {
                volume_id,
                bucket,
                prefix,
                source_dir,
            } => {
                self.handle_export_bucket_prefix(&mut guard, volume_id, bucket, prefix, source_dir)
            }
            session_req => {
                self.handle_session_request(&mut guard, env.session_id, env.seq, session_req)
            }
        };

        self.check_not_fatal()?;
        if result.is_ok() {
            self.condvar.notify_all();
        }
        result
    }

    fn append_and_apply_locked(
        &self,
        state: &mut ServiceState,
        cmd: LogCommand,
    ) -> Result<(u64, VolumeResponse), VolumeError> {
        self.check_not_fatal()?;
        let encoded = cmd.encode()?;
        let idx = self.log.append(&encoded)?;
        self.check_not_fatal()?;
        let resp = apply_log_command(state, &*self.store, idx, cmd, false)?;
        state.last_applied_index = idx;
        self.last_synced_log_index.fetch_max(idx, Ordering::Release);
        Ok((idx, resp))
    }

    fn maybe_auto_flush_locked(
        &self,
        state: &mut ServiceState,
        volume_id: VolumeId,
    ) -> Result<(), VolumeError> {
        let should_flush = {
            let Some(vol) = state.volumes.get(&volume_id) else {
                return Ok(());
            };
            !vol.dirty_shards.is_empty() && vol.dirty_ops >= vol.flush_threshold()
        };
        if !should_flush {
            return Ok(());
        }
        let log_index = state.last_applied_index;
        let root_blob = {
            let vol = state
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
            state,
            LogCommand::RootFlushed {
                volume_id,
                root_blob,
                log_index,
            },
        )?;
        Ok(())
    }

    fn handle_create_volume(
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

    #[allow(clippy::too_many_arguments)]
    fn handle_open_session(
        &self,
        state: &mut ServiceState,
        volume_id: VolumeId,
        tenant_id: TenantId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        client_instance: u64,
        held_leases: Vec<HeldLease>,
    ) -> Result<VolumeResponse, VolumeError> {
        match state.volumes.get(&volume_id) {
            Some(vol) if vol.config.tenant_id == tenant_id => {}
            Some(_) => {
                eprintln!(
                    "rvisor-infra-volume: OpenSession rejected: volume={volume_id} caller_tenant={tenant_id} job=({},{})",
                    job_id.shard, job_id.sequence
                );
                return Err(VolumeError::NoSuchVolume(volume_id));
            }
            None => return Err(VolumeError::NoSuchVolume(volume_id)),
        }
        if let Some(existing) = state.active_sessions.get(&(volume_id, job_id))
            && placement_epoch < existing.placement_epoch
        {
            return Err(VolumeError::StalePlacementEpoch {
                current: existing.placement_epoch,
                offered: placement_epoch,
            });
        }

        let now_unix_ms = self.clock.now_unix_ms();
        let resumed_recall_deadline_ms = now_unix_ms.saturating_add(self.config.recall_silence_ms);
        let (_, mut resp) = self.append_and_apply_locked(
            state,
            LogCommand::OpenSession {
                volume_id,
                tenant_id,
                job_id,
                placement_epoch,
                client_instance,
                now_unix_ms,
                resumed_recall_deadline_ms,
                held_leases,
            },
        )?;
        if let VolumeResponse::SessionOpened { leader_term, .. } = &mut resp {
            *leader_term = self.log.leader_term();
        }
        Ok(resp)
    }

    fn handle_snapshot_volume(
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

    fn handle_session_request(
        &self,
        state: &mut ServiceState,
        session_id: SessionId,
        seq: u64,
        req: VolumeRequest,
    ) -> Result<VolumeResponse, VolumeError> {
        let (volume_id, job_id) = state.resolve_session(session_id)?;

        // Idempotent retry check for committed replies.
        if seq > 0
            && let Some(session) = state.active_sessions.get(&(volume_id, job_id))
            && let Some(cached) = session.applied_seqs.get(&seq)
        {
            return Ok(cached.clone());
        }

        let now = self.clock.now_unix_ms();

        // Check read-only ops and pre-flight recall triggers before appending to WAL.
        match &req {
            VolumeRequest::Lookup { parent, .. } => {
                if let Some((root_dir, holder)) = state
                    .volumes
                    .get(&volume_id)
                    .ok_or(VolumeError::NoSuchVolume(volume_id))?
                    .conflicting_dir_lease(*parent, job_id)
                {
                    self.issue_dir_recall_locked(
                        state,
                        volume_id,
                        root_dir,
                        RecallReason::DirLookup,
                        now,
                    )?;
                    return Err(VolumeError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: holder,
                    });
                }
                return apply_read_only_request(state, volume_id, job_id, &req);
            }
            VolumeRequest::Readdir { dir } => {
                if let Some((root_dir, holder)) = state
                    .volumes
                    .get(&volume_id)
                    .ok_or(VolumeError::NoSuchVolume(volume_id))?
                    .conflicting_dir_lease(*dir, job_id)
                {
                    self.issue_dir_recall_locked(
                        state,
                        volume_id,
                        root_dir,
                        RecallReason::DirLookup,
                        now,
                    )?;
                    return Err(VolumeError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: holder,
                    });
                }
                return apply_read_only_request(state, volume_id, job_id, &req);
            }
            VolumeRequest::Getattr { inode } => {
                let conflict = {
                    let vol = state
                        .volumes
                        .get(&volume_id)
                        .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                    vol.conflicting_dir_lease(*inode, job_id).or_else(|| {
                        vol.inodes
                            .get(inode)
                            .and_then(|n| vol.conflicting_dir_lease(n.attr.parent, job_id))
                    })
                };
                if let Some((root_dir, holder)) = conflict {
                    self.issue_dir_recall_locked(
                        state,
                        volume_id,
                        root_dir,
                        RecallReason::DirLookup,
                        now,
                    )?;
                    return Err(VolumeError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: holder,
                    });
                }
                return apply_read_only_request(state, volume_id, job_id, &req);
            }
            VolumeRequest::CheckWritableSharedMmap { .. } | VolumeRequest::GetExtents { .. } => {
                return apply_read_only_request(state, volume_id, job_id, &req);
            }
            _ => {}
        }

        // Pre-flight conflict & recall checks for mutating/lease operations so recalls are
        // logged cleanly without polluting applied_seqs or mutating state on transient conflicts.
        if let Some(early) =
            self.preflight_conflicts_and_recalls(state, volume_id, job_id, now, &req)?
        {
            return early;
        }

        // Dry-run validation before writing to WAL so invalid requests never clutter the log.
        validate_mutating_request(state, &self.config, volume_id, job_id, &req)?;

        let recall_deadline_ms = now.saturating_add(self.config.recall_silence_ms);
        let max_session_dedup_entries =
            u32::try_from(self.config.max_session_dedup_entries).unwrap_or(u32::MAX);
        let (_, resp) = self.append_and_apply_locked(
            state,
            LogCommand::SessionOp {
                session_id,
                seq,
                now_unix_ms: now,
                recall_deadline_ms,
                max_session_dedup_entries,
                request: req,
            },
        )?;

        self.maybe_auto_flush_locked(state, volume_id)?;
        Ok(resp)
    }

    fn issue_dir_recall_locked(
        &self,
        state: &mut ServiceState,
        volume_id: VolumeId,
        dir_inode: InodeId,
        reason: RecallReason,
        now_ms: u64,
    ) -> Result<(), VolumeError> {
        let needs_log = {
            let vol = state
                .volumes
                .get(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            vol.dir_leases
                .get(&dir_inode)
                .is_some_and(|dl| dl.recall.is_none())
        };
        if needs_log {
            let deadline = now_ms.saturating_add(self.config.recall_silence_ms);
            self.append_and_apply_locked(
                state,
                LogCommand::IssueDirRecall {
                    volume_id,
                    dir_inode,
                    reason,
                    issued_at_ms: now_ms,
                    silence_deadline_ms: deadline,
                },
            )?;
        }
        Ok(())
    }

    fn issue_file_recall_locked(
        &self,
        state: &mut ServiceState,
        volume_id: VolumeId,
        inode: InodeId,
        targets: Vec<JobId>,
        reason: RecallReason,
        now_ms: u64,
    ) -> Result<(), VolumeError> {
        let fresh_targets: Vec<JobId> = {
            let vol = state
                .volumes
                .get(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            let Some(leases) = vol.file_leases.get(&inode) else {
                return Ok(());
            };
            targets
                .into_iter()
                .filter(|j| leases.get(j).is_some_and(|l| l.recall.is_none()))
                .collect()
        };
        if !fresh_targets.is_empty() {
            let deadline = now_ms.saturating_add(self.config.recall_silence_ms);
            self.append_and_apply_locked(
                state,
                LogCommand::IssueFileRecall {
                    volume_id,
                    inode,
                    targets: fresh_targets,
                    reason,
                    issued_at_ms: now_ms,
                    silence_deadline_ms: deadline,
                },
            )?;
        }
        Ok(())
    }

    fn preflight_conflicts_and_recalls(
        &self,
        state: &mut ServiceState,
        volume_id: VolumeId,
        job_id: JobId,
        now_ms: u64,
        req: &VolumeRequest,
    ) -> Result<Option<Result<VolumeResponse, VolumeError>>, VolumeError> {
        match req {
            VolumeRequest::Create { parent, .. }
            | VolumeRequest::Mkdir { parent, .. }
            | VolumeRequest::Symlink { parent, .. } => {
                if let Some((root_dir, holder)) = state
                    .volumes
                    .get(&volume_id)
                    .ok_or(VolumeError::NoSuchVolume(volume_id))?
                    .conflicting_dir_lease(*parent, job_id)
                {
                    self.issue_dir_recall_locked(
                        state,
                        volume_id,
                        root_dir,
                        RecallReason::DirMutation,
                        now_ms,
                    )?;
                    return Ok(Some(Err(VolumeError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: holder,
                    })));
                }
            }
            VolumeRequest::Unlink { parent, name, .. } => {
                let conflict = {
                    let vol = state
                        .volumes
                        .get(&volume_id)
                        .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                    vol.conflicting_dir_lease(*parent, job_id).or_else(|| {
                        vol.inodes
                            .get(parent)
                            .and_then(|p| p.entries.get(name))
                            .and_then(|&child| vol.conflicting_dir_lease(child, job_id))
                    })
                };
                if let Some((root_dir, holder)) = conflict {
                    self.issue_dir_recall_locked(
                        state,
                        volume_id,
                        root_dir,
                        RecallReason::DirMutation,
                        now_ms,
                    )?;
                    return Ok(Some(Err(VolumeError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: holder,
                    })));
                }
            }
            VolumeRequest::Rename {
                old_parent,
                old_name,
                new_parent,
                new_name,
            } => {
                let mut conflicts = Vec::new();
                {
                    let vol = state
                        .volumes
                        .get(&volume_id)
                        .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                    for cand in [*old_parent, *new_parent] {
                        if let Some(c) = vol.conflicting_dir_lease(cand, job_id)
                            && !conflicts.contains(&c)
                        {
                            conflicts.push(c);
                        }
                    }
                    if let Some(&src_ino) = vol
                        .inodes
                        .get(old_parent)
                        .and_then(|p| p.entries.get(old_name))
                        && let Some(c) = vol.conflicting_dir_lease(src_ino, job_id)
                        && !conflicts.contains(&c)
                    {
                        conflicts.push(c);
                    }
                    if let Some(&dst_ino) = vol
                        .inodes
                        .get(new_parent)
                        .and_then(|p| p.entries.get(new_name))
                        && let Some(c) = vol.conflicting_dir_lease(dst_ino, job_id)
                        && !conflicts.contains(&c)
                    {
                        conflicts.push(c);
                    }
                }
                if !conflicts.is_empty() {
                    let first = conflicts[0];
                    for (root_dir, _) in conflicts {
                        self.issue_dir_recall_locked(
                            state,
                            volume_id,
                            root_dir,
                            RecallReason::RenameConflict,
                            now_ms,
                        )?;
                    }
                    return Ok(Some(Err(VolumeError::DirLeasePendingRecall {
                        dir_inode: first.0,
                        holder_job_id: first.1,
                    })));
                }
            }
            VolumeRequest::AcquireLease { inode, mode } => {
                let (quiescing, dir_conflict, file_conflicts, reason) = {
                    let vol = state
                        .volumes
                        .get(&volume_id)
                        .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                    if vol.quiescing {
                        (true, None, Vec::new(), RecallReason::WriteConflict)
                    } else {
                        let node = vol
                            .inodes
                            .get(inode)
                            .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
                        if node.attr.kind != FileKind::Regular {
                            return Ok(Some(Err(VolumeError::IsDir(*inode))));
                        }
                        let dc = vol.conflicting_dir_lease(node.attr.parent, job_id);
                        let mut fc = Vec::new();
                        let reason = match mode {
                            LeaseMode::Exclusive => RecallReason::ExclusiveConflict,
                            LeaseMode::SharedWrite => RecallReason::WriteConflict,
                        };
                        if let Some(leases) = vol.file_leases.get(inode) {
                            for (&other_job, lease) in leases {
                                if other_job == job_id {
                                    continue;
                                }
                                let conflicts = match (mode, lease.mode) {
                                    (LeaseMode::Exclusive, _) => true,
                                    (LeaseMode::SharedWrite, LeaseMode::Exclusive) => true,
                                    (LeaseMode::SharedWrite, LeaseMode::SharedWrite) => false,
                                };
                                if conflicts {
                                    fc.push(other_job);
                                }
                            }
                        }
                        (false, dc, fc, reason)
                    }
                };
                if quiescing {
                    return Ok(Some(Err(VolumeError::QuiesceInProgress(volume_id))));
                }
                if let Some((root_dir, holder)) = dir_conflict {
                    self.issue_dir_recall_locked(
                        state,
                        volume_id,
                        root_dir,
                        RecallReason::DirLookup,
                        now_ms,
                    )?;
                    return Ok(Some(Err(VolumeError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: holder,
                    })));
                }
                if !file_conflicts.is_empty() {
                    let first_holder = file_conflicts[0];
                    self.issue_file_recall_locked(
                        state,
                        volume_id,
                        *inode,
                        file_conflicts,
                        reason,
                        now_ms,
                    )?;
                    return Ok(Some(Ok(VolumeResponse::LeasePendingRecall {
                        holder_job_id: first_holder,
                    })));
                }
            }
            VolumeRequest::AcquireDirLease { dir_inode, .. } => {
                let (quiescing, conflict) = {
                    let vol = state
                        .volumes
                        .get(&volume_id)
                        .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                    if vol.quiescing {
                        (true, None)
                    } else {
                        let node = vol
                            .inodes
                            .get(dir_inode)
                            .ok_or_else(|| VolumeError::NotFound(format!("inode {dir_inode}")))?;
                        if node.attr.kind != FileKind::Directory {
                            return Ok(Some(Err(VolumeError::NotDir(*dir_inode))));
                        }
                        (false, vol.conflicting_dir_lease(*dir_inode, job_id))
                    }
                };
                if quiescing {
                    return Ok(Some(Err(VolumeError::QuiesceInProgress(volume_id))));
                }
                if let Some((root_dir, holder)) = conflict {
                    self.issue_dir_recall_locked(
                        state,
                        volume_id,
                        root_dir,
                        RecallReason::ExclusiveConflict,
                        now_ms,
                    )?;
                    return Ok(Some(Ok(VolumeResponse::DirLeasePendingRecall {
                        holder_job_id: holder,
                    })));
                }
            }
            VolumeRequest::Truncate { inode, .. } | VolumeRequest::Setattr { inode, .. } => {
                let is_size_change = matches!(
                    req,
                    VolumeRequest::Truncate { .. } | VolumeRequest::Setattr { size: Some(_), .. }
                );
                let (dir_conflict, file_holder) = {
                    let vol = state
                        .volumes
                        .get(&volume_id)
                        .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                    let dc = vol.conflicting_dir_lease(*inode, job_id).or_else(|| {
                        vol.inodes
                            .get(inode)
                            .and_then(|n| vol.conflicting_dir_lease(n.attr.parent, job_id))
                    });
                    let fh = if is_size_change {
                        vol.exclusive_file_holder(*inode)
                            .filter(|&holder| holder != job_id)
                    } else {
                        None
                    };
                    (dc, fh)
                };
                if let Some((root_dir, holder_job_id)) = dir_conflict {
                    self.issue_dir_recall_locked(
                        state,
                        volume_id,
                        root_dir,
                        RecallReason::DirMutation,
                        now_ms,
                    )?;
                    return Ok(Some(Err(VolumeError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id,
                    })));
                }
                if let Some(holder_job_id) = file_holder {
                    self.issue_file_recall_locked(
                        state,
                        volume_id,
                        *inode,
                        vec![holder_job_id],
                        RecallReason::TruncateConflict,
                        now_ms,
                    )?;
                    return Ok(Some(Err(VolumeError::LeasePendingRecall {
                        inode: *inode,
                        holder_job_id,
                    })));
                }
            }
            VolumeRequest::Lock {
                inode,
                owner,
                kind,
                start,
                len,
            } if *kind != LockKind::Unlock => {
                // Another job holding an Exclusive lease may have local locks not yet handed over;
                // recall it first so it calls HandoverLocks + Publish + ReleaseLease (`B:F14.5`).
                let (holder, contended_reply) = {
                    let vol = state
                        .volumes
                        .get(&volume_id)
                        .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                    let holder = vol.file_leases.get(inode).and_then(|leases| {
                        leases.iter().find_map(|(&other_job, l)| {
                            if other_job != job_id && l.mode == LeaseMode::Exclusive {
                                Some(other_job)
                            } else {
                                None
                            }
                        })
                    });
                    let contended = if holder.is_none()
                        && let Some(node) = vol.inodes.get(inode)
                        && node.attr.kind == FileKind::Regular
                        && let Some(inode_locks) = vol.locks.get(inode)
                    {
                        let (lo, hi) = lock_range_inclusive(*start, *len);
                        if has_lock_conflict(inode_locks, (job_id, *owner), *kind, lo, hi) {
                            let (extent_versions, extent_versions_truncated) =
                                if node.extents.len() <= MAX_LOCK_EXTENT_VERSIONS {
                                    (
                                        node.extents
                                            .values()
                                            .map(|e| (e.file_offset, e.version))
                                            .collect(),
                                        false,
                                    )
                                } else {
                                    (Vec::new(), true)
                                };
                            Some(VolumeResponse::Lock {
                                result: LockResult::Contended,
                                revalidated_size: node.attr.size,
                                extent_versions,
                                extent_versions_truncated,
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    (holder, contended)
                };
                if let Some(holder_job_id) = holder {
                    self.issue_file_recall_locked(
                        state,
                        volume_id,
                        *inode,
                        vec![holder_job_id],
                        RecallReason::ExclusiveConflict,
                        now_ms,
                    )?;
                    return Ok(Some(Err(VolumeError::LeasePendingRecall {
                        inode: *inode,
                        holder_job_id,
                    })));
                }
                // Contended lock attempts mutate no state; reply without appending a WAL/Raft
                // entry or cloning VolumeState (`#1465` item 3).
                if let Some(reply) = contended_reply {
                    return Ok(Some(Ok(reply)));
                }
            }
            _ => {}
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_import_bucket_prefix(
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

    fn handle_export_bucket_prefix(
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

fn apply_read_only_request(
    state: &ServiceState,
    volume_id: VolumeId,
    job_id: JobId,
    req: &VolumeRequest,
) -> Result<VolumeResponse, VolumeError> {
    let vol = state
        .volumes
        .get(&volume_id)
        .ok_or(VolumeError::NoSuchVolume(volume_id))?;
    match req {
        VolumeRequest::Lookup { parent, name } => {
            validate_name(name)?;
            let dir = vol
                .inodes
                .get(parent)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {parent}")))?;
            if dir.attr.kind != FileKind::Directory {
                return Err(VolumeError::NotDir(*parent));
            }
            let &child_ino = dir
                .entries
                .get(name)
                .ok_or_else(|| VolumeError::NotFound(format!("{parent}/{name}")))?;
            let child = vol
                .inodes
                .get(&child_ino)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {child_ino}")))?;
            Ok(VolumeResponse::Attr {
                attr: child.attr.clone(),
            })
        }
        VolumeRequest::Readdir { dir } => {
            let dir_node = vol
                .inodes
                .get(dir)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {dir}")))?;
            if dir_node.attr.kind != FileKind::Directory {
                return Err(VolumeError::NotDir(*dir));
            }
            let mut entries = Vec::with_capacity(dir_node.entries.len());
            for (name, &child_ino) in &dir_node.entries {
                if let Some(child) = vol.inodes.get(&child_ino) {
                    entries.push(DirEntry {
                        name: name.clone(),
                        inode: child_ino,
                        kind: child.attr.kind,
                    });
                }
            }
            Ok(VolumeResponse::Readdir { entries })
        }
        VolumeRequest::Getattr { inode } => {
            let node = vol
                .inodes
                .get(inode)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
            let (extents, has_more_extents) =
                pack_extent_page(node.extents.values(), DEFAULT_EXTENT_PAGE_BYTES);
            Ok(VolumeResponse::Getattr {
                attr: node.attr.clone(),
                extents,
                has_more_extents,
            })
        }
        VolumeRequest::GetExtents {
            inode,
            after_offset,
            max_bytes,
        } => {
            let node = vol
                .inodes
                .get(inode)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
            let budget = if *max_bytes == 0 {
                DEFAULT_EXTENT_PAGE_BYTES
            } else {
                (*max_bytes as usize).min(MAX_EXTENT_PAGE_BYTES)
            };
            let (extents, has_more) = match after_offset {
                None => pack_extent_page(node.extents.values(), budget),
                Some(off) => pack_extent_page(
                    node.extents
                        .range((Bound::Excluded(*off), Bound::Unbounded))
                        .map(|(_, e)| e),
                    budget,
                ),
            };
            Ok(VolumeResponse::Extents {
                size: node.attr.size,
                extents,
                has_more,
            })
        }
        VolumeRequest::CheckWritableSharedMmap { inode } => {
            let node = vol
                .inodes
                .get(inode)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
            if node.attr.kind != FileKind::Regular {
                return Err(VolumeError::IsDir(*inode));
            }
            let holder_epoch = vol
                .file_leases
                .get(inode)
                .and_then(|m| m.get(&job_id))
                .and_then(|l| (l.mode == LeaseMode::Exclusive).then_some(l.epoch));
            Ok(VolumeResponse::WritableSharedMmapAllowed {
                allowed: holder_epoch.is_some(),
                holder_epoch,
            })
        }
        _ => Err(VolumeError::InvalidArgument(
            "non-read-only request dispatched to read-only handler".into(),
        )),
    }
}

fn validate_mutating_request(
    state: &ServiceState,
    config: &VolumeServiceConfig,
    volume_id: VolumeId,
    job_id: JobId,
    req: &VolumeRequest,
) -> Result<(), VolumeError> {
    if let VolumeRequest::AcquireDirLease {
        reserved_ino_count, ..
    } = req
        && *reserved_ino_count > config.max_dir_lease_inodes
    {
        return Err(VolumeError::InvalidArgument(format!(
            "reserved_ino_count {reserved_ino_count} exceeds {}",
            config.max_dir_lease_inodes
        )));
    }
    if let VolumeRequest::PublishDirBatch { ops, .. } = req
        && ops.len() > config.max_dir_batch_ops
    {
        return Err(VolumeError::InvalidArgument(format!(
            "dir batch has {} ops, max is {}",
            ops.len(),
            config.max_dir_batch_ops
        )));
    }
    // Dry-run against a clone of the single volume state (fast, guarantees 100% identical checks).
    let mut vol_clone = state
        .volumes
        .get(&volume_id)
        .ok_or(VolumeError::NoSuchVolume(volume_id))?
        .clone();
    let _ = apply_volume_mutation(&mut vol_clone, job_id, 0, 0, req)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Deterministic state-machine application (live + WAL replay)
// ---------------------------------------------------------------------------

fn take_inode(next: &mut InodeId) -> Result<InodeId, VolumeError> {
    let inode = *next;
    *next = inode
        .checked_add(1)
        .ok_or_else(|| VolumeError::InvalidArgument("inode space exhausted".into()))?;
    Ok(inode)
}

fn validate_import<'a>(
    vol: &VolumeState,
    target_dir: InodeId,
    paths: impl Iterator<Item = (&'a [String], u64)>,
) -> Result<(), VolumeError> {
    vol.config.ownership.map_to_canonical(0, 0)?;
    let mut created_names = BTreeMap::new();
    let mut changed_inodes = BTreeMap::new();
    let mut inodes = vol.used_inodes;
    let mut bytes = vol.used_bytes;
    let mut next_inode = vol.next_inode;
    let mut imported = 0u64;
    for (path, size) in paths {
        let mut parent = target_dir;
        for (i, name) in path.iter().enumerate() {
            let key = (parent, name.as_str());
            let existing = created_names
                .get(&key)
                .or_else(|| vol.inodes.get(&parent)?.entries.get(name))
                .map(|&inode| match changed_inodes.get(&inode) {
                    Some(&(kind, size)) => Ok((inode, kind, size)),
                    None => vol
                        .inodes
                        .get(&inode)
                        .map(|node| (inode, node.attr.kind, node.attr.size))
                        .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}"))),
                })
                .transpose()?;
            let last = i + 1 == path.len();
            let (inode, old_size) = match existing {
                Some((inode, FileKind::Directory, _)) if !last => {
                    parent = inode;
                    continue;
                }
                Some((inode, _, _)) if !last => return Err(VolumeError::NotDir(inode)),
                Some((inode, FileKind::Directory, _)) => return Err(VolumeError::IsDir(inode)),
                Some((_, FileKind::Symlink, _)) => {
                    return Err(VolumeError::AlreadyExists(format!("{parent}/{name}")));
                }
                Some((inode, FileKind::Regular, old)) => (inode, old),
                None => {
                    let id = take_inode(&mut next_inode)?;
                    created_names.insert(key, id);
                    inodes =
                        checked_quota_usage(QuotaKind::Inodes, inodes, 1, vol.config.max_inodes)?;
                    (id, 0)
                }
            };
            let (kind, new_size) = if last {
                (FileKind::Regular, size)
            } else {
                (FileKind::Directory, 0)
            };
            bytes = if new_size >= old_size {
                checked_quota_usage(
                    QuotaKind::Bytes,
                    bytes,
                    new_size - old_size,
                    vol.config.max_bytes,
                )?
            } else {
                bytes
                    .checked_sub(old_size - new_size)
                    .ok_or_else(|| VolumeError::CorruptLog("byte quota underflow".into()))?
            };
            changed_inodes.insert(inode, (kind, new_size));
            parent = inode;
        }
        imported = imported.checked_add(size).ok_or_else(|| {
            VolumeError::InvalidArgument("import byte count overflows u64".into())
        })?;
    }
    Ok(())
}

fn apply_import(
    vol: &mut VolumeState,
    target_dir: InodeId,
    now_unix_ms: u64,
    files: &[ResolvedImportFile],
) -> Result<VolumeResponse, VolumeError> {
    let (uid, gid) = vol.config.ownership.map_to_canonical(0, 0)?;
    let mut files_imported = 0u64;
    let mut dirs_created = 0u64;
    let mut bytes_imported = 0u64;

    for file in files {
        let mut cur_dir = target_dir;
        let depth = file.rel_path.len();
        for dir_name in &file.rel_path[..depth - 1] {
            let existing = vol
                .inodes
                .get(&cur_dir)
                .and_then(|d| d.entries.get(dir_name).copied());
            if let Some(child_ino) = existing {
                let child = vol
                    .inodes
                    .get(&child_ino)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {child_ino}")))?;
                if child.attr.kind != FileKind::Directory {
                    return Err(VolumeError::NotDir(child_ino));
                }
                cur_dir = child_ino;
            } else {
                let inode = take_inode(&mut vol.next_inode)?;
                cur_dir = vol
                    .create_directory_or_symlink(
                        cur_dir,
                        dir_name,
                        0o755,
                        0,
                        0,
                        now_unix_ms,
                        Some(inode),
                        None,
                    )?
                    .inode;
                dirs_created += 1;
            }
        }

        let file_name = &file.rel_path[depth - 1];
        let existing = vol
            .inodes
            .get(&cur_dir)
            .and_then(|d| d.entries.get(file_name).copied());

        if let Some(old_ino) = existing {
            let existing = vol
                .inodes
                .get(&old_ino)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {old_ino}")))?;
            if existing.attr.kind == FileKind::Symlink {
                return Err(VolumeError::AlreadyExists(format!("{cur_dir}/{file_name}")));
            }
            if existing.attr.kind == FileKind::Directory {
                return Err(VolumeError::IsDir(old_ino));
            }
            let old_size = existing.attr.size;
            if file.size > old_size {
                vol.check_byte_quota(file.size - old_size)?;
                vol.used_bytes += file.size - old_size;
            } else {
                vol.used_bytes = vol.used_bytes.saturating_sub(old_size - file.size);
            }
            let mut extents = BTreeMap::new();
            for delta in &file.extents {
                vol.record_backing_blobs(&delta.backing);
                apply_extent_delta(&mut extents, delta.clone())?;
            }
            if let Some(node) = vol.inodes.get_mut(&old_ino) {
                node.extents = extents;
                node.attr.size = file.size;
                node.attr.mtime_unix_ms = file.mtime_unix_ms;
            }
            vol.mark_dirty_inode(old_ino);
        } else {
            let new_ino = take_inode(&mut vol.next_inode)?;
            vol.check_inode_quota(1)?;
            vol.check_byte_quota(file.size)?;
            let mut extents = BTreeMap::new();
            for delta in &file.extents {
                vol.record_backing_blobs(&delta.backing);
                apply_extent_delta(&mut extents, delta.clone())?;
            }
            vol.inodes.insert(
                new_ino,
                TreeInode {
                    attr: InodeAttr {
                        symlink_target: None,
                        inode: new_ino,
                        parent: cur_dir,
                        kind: FileKind::Regular,
                        mode: 0o644,
                        uid,
                        gid,
                        size: file.size,
                        mtime_unix_ms: file.mtime_unix_ms,
                        atime_unix_ms: now_unix_ms,
                        nlink: 1,
                    },
                    entries: BTreeMap::new(),
                    extents,
                },
            );
            if let Some(parent_node) = vol.inodes.get_mut(&cur_dir) {
                parent_node.entries.insert(file_name.clone(), new_ino);
                parent_node.attr.mtime_unix_ms = now_unix_ms;
            }
            vol.used_inodes += 1;
            vol.used_bytes += file.size;
            vol.mark_dirty_inode(cur_dir);
            vol.mark_dirty_inode(new_ino);
        }

        files_imported += 1;
        bytes_imported = bytes_imported.checked_add(file.size).ok_or_else(|| {
            VolumeError::InvalidArgument("import byte count overflows u64".into())
        })?;
    }

    Ok(VolumeResponse::ImportBucket {
        files_imported,
        dirs_created,
        bytes_imported,
    })
}

fn apply_log_command(
    state: &mut ServiceState,
    store: &dyn BlobStore,
    _log_index: u64,
    cmd: LogCommand,
    is_replay: bool,
) -> Result<VolumeResponse, VolumeError> {
    match cmd {
        LogCommand::CreateVolume {
            volume_id,
            config: vol_cfg,
            initial_root_blob,
            created_unix_ms,
        } => {
            let cow_tree = if !initial_root_blob.is_zero() {
                load_recovery_tree(store, initial_root_blob)?.unwrap_or(CowVolumeTree {
                    shard_blobs: BTreeMap::new(),
                    committed_root: initial_root_blob,
                    committed_log_index: 0,
                })
            } else {
                CowVolumeTree::default()
            };
            let vol = VolumeState::new(vol_cfg, created_unix_ms, cow_tree);
            state.volumes.insert(volume_id, vol);
            state.bump_root_set_epoch();
            Ok(VolumeResponse::VolumeCreated {
                volume_id,
                root_inode: ROOT_INODE,
                root_blob: initial_root_blob,
            })
        }
        LogCommand::OpenSession {
            volume_id,
            tenant_id,
            job_id,
            placement_epoch,
            client_instance,
            now_unix_ms: _,
            resumed_recall_deadline_ms,
            held_leases,
        } => {
            let vol = match state.volumes.get(&volume_id) {
                Some(vol) if vol.config.tenant_id == tenant_id => vol,
                Some(_) => {
                    eprintln!(
                        "rvisor-infra-volume: OpenSession rejected on apply: volume={volume_id} caller_tenant={tenant_id} job=({},{})",
                        job_id.shard, job_id.sequence
                    );
                    return Err(VolumeError::NoSuchVolume(volume_id));
                }
                None => return Err(VolumeError::NoSuchVolume(volume_id)),
            };

            let mut revoked_leases = Vec::new();
            for held in &held_leases {
                let valid = match *held {
                    HeldLease::File { inode, mode, epoch } => vol
                        .file_leases
                        .get(&inode)
                        .and_then(|m| m.get(&job_id))
                        .is_some_and(|l| l.mode == mode && l.epoch == epoch),
                    HeldLease::Dir { dir_inode, epoch } => vol
                        .dir_leases
                        .get(&dir_inode)
                        .is_some_and(|dl| dl.job_id == job_id && dl.epoch == epoch),
                };
                if !valid {
                    revoked_leases.push(*held);
                }
            }

            let applied_seqs = if let Some(old) = state.active_sessions.remove(&(volume_id, job_id))
            {
                state.session_to_key.remove(&old.session_id);
                state.fenced_sessions.insert(old.session_id);
                if client_instance != 0
                    && old.client_instance == client_instance
                    && old.placement_epoch == placement_epoch
                {
                    old.applied_seqs
                } else {
                    BTreeMap::new()
                }
            } else {
                BTreeMap::new()
            };

            let session_id = state.next_session_id;
            state.next_session_id = state.next_session_id.saturating_add(1);
            state.active_sessions.insert(
                (volume_id, job_id),
                SessionState {
                    session_id,
                    tenant_id,
                    placement_epoch,
                    client_instance,
                    applied_seqs,
                },
            );
            state.session_to_key.insert(session_id, (volume_id, job_id));

            // A job resuming at a placement epoch strictly newer than the one its pause was
            // announced under ends that pause; reopen at the same epoch keeps the pause.
            // Opening a session is hearing from the job, so every pending recall on a lease
            // it still holds gets one normal recall interval from the resume time.
            if state
                .pauses
                .get(&job_id)
                .is_some_and(|p| placement_epoch > p.announced_epoch)
            {
                state.pauses.remove(&job_id);
                state.reschedule_job_recalls(job_id, Some(resumed_recall_deadline_ms));
            }

            Ok(VolumeResponse::SessionOpened {
                session_id,
                leader_term: LeaderTerm(1),
                revoked_leases,
            })
        }
        LogCommand::SessionOp {
            session_id,
            seq,
            now_unix_ms,
            recall_deadline_ms,
            max_session_dedup_entries,
            request,
        } => {
            let (volume_id, job_id) = state.resolve_session(session_id)?;
            if seq > 0
                && let Some(session) = state.active_sessions.get(&(volume_id, job_id))
                && let Some(cached) = session.applied_seqs.get(&seq)
            {
                return Ok(cached.clone());
            }

            let vol = state
                .volumes
                .get_mut(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            let tail_len_before = vol.unflushed_tail_blobs.len();
            let resp =
                apply_volume_mutation(vol, job_id, now_unix_ms, recall_deadline_ms, &request)?;
            if vol.unflushed_tail_blobs.len() != tail_len_before {
                state.bump_root_set_epoch();
            }

            if seq > 0
                && !matches!(
                    resp,
                    VolumeResponse::LeasePendingRecall { .. }
                        | VolumeResponse::DirLeasePendingRecall { .. }
                )
                && let Some(session) = state.active_sessions.get_mut(&(volume_id, job_id))
            {
                session.applied_seqs.insert(seq, resp.clone());
                let dedup_cap = max_session_dedup_entries as usize;
                while session.applied_seqs.len() > dedup_cap {
                    if let Some(&oldest) = session.applied_seqs.keys().next() {
                        session.applied_seqs.remove(&oldest);
                    } else {
                        break;
                    }
                }
            }

            Ok(resp)
        }
        LogCommand::AnnouncePause {
            job_id,
            until_unix_ms,
            announced_epoch,
        } => {
            let mut pause_lowered = false;
            match state.pauses.get_mut(&job_id) {
                Some(existing) if announced_epoch > existing.announced_epoch => {
                    pause_lowered = until_unix_ms < existing.until_unix_ms;
                    *existing = PauseState {
                        until_unix_ms,
                        announced_epoch,
                    };
                }
                Some(existing) if announced_epoch == existing.announced_epoch => {
                    existing.until_unix_ms = existing.until_unix_ms.max(until_unix_ms);
                }
                Some(_) => {
                    // Ignore stale pause announcement from an older placement epoch.
                }
                None => {
                    state.pauses.insert(
                        job_id,
                        PauseState {
                            until_unix_ms,
                            announced_epoch,
                        },
                    );
                }
            }
            if pause_lowered {
                state.reschedule_job_recalls(job_id, None);
            }
            Ok(VolumeResponse::Unit)
        }
        LogCommand::IssueFileRecall {
            volume_id,
            inode,
            targets,
            reason,
            issued_at_ms,
            silence_deadline_ms,
        } => {
            let mut scheduled = Vec::new();
            if let Some(vol) = state.volumes.get_mut(&volume_id)
                && let Some(leases) = vol.file_leases.get_mut(&inode)
            {
                for target_job in targets {
                    if let Some(lease) = leases.get_mut(&target_job)
                        && lease.recall.is_none()
                    {
                        let recall = RecallState {
                            issued_at_ms,
                            silence_deadline_ms,
                            last_bytes_remaining: None,
                            reason,
                        };
                        let eff_deadline = effective_recall_deadline(
                            &recall,
                            target_job,
                            &state.pauses,
                            state.leader_grace_until_ms,
                        );
                        lease.recall = Some(recall);
                        scheduled.push((
                            eff_deadline,
                            RecallExpiryTarget::File {
                                inode,
                                job_id: target_job,
                                epoch: lease.epoch,
                            },
                        ));
                    }
                }
            }
            for (deadline_ms, target) in scheduled {
                state.schedule_recall_expiry(deadline_ms, volume_id, target);
            }
            Ok(VolumeResponse::Unit)
        }
        LogCommand::IssueDirRecall {
            volume_id,
            dir_inode,
            reason,
            issued_at_ms,
            silence_deadline_ms,
        } => {
            let issued = if let Some(vol) = state.volumes.get_mut(&volume_id)
                && let Some(dl) = vol.dir_leases.get_mut(&dir_inode)
                && dl.recall.is_none()
            {
                let recall = RecallState {
                    issued_at_ms,
                    silence_deadline_ms,
                    last_bytes_remaining: None,
                    reason,
                };
                let eff_deadline = effective_recall_deadline(
                    &recall,
                    dl.job_id,
                    &state.pauses,
                    state.leader_grace_until_ms,
                );
                dl.recall = Some(recall);
                Some((eff_deadline, dl.epoch))
            } else {
                None
            };
            if let Some((eff_deadline, epoch)) = issued {
                state.schedule_recall_expiry(
                    eff_deadline,
                    volume_id,
                    RecallExpiryTarget::Dir { dir_inode, epoch },
                );
            }
            Ok(VolumeResponse::Unit)
        }
        LogCommand::StartQuiesce {
            volume_id,
            issued_at_ms,
            silence_deadline_ms,
        } => {
            let mut scheduled = Vec::new();
            if let Some(vol) = state.volumes.get_mut(&volume_id) {
                vol.quiescing = true;
                for (&inode, leases) in &mut vol.file_leases {
                    for (&job_id, lease) in leases.iter_mut() {
                        if lease.recall.is_none() {
                            let recall = RecallState {
                                issued_at_ms,
                                silence_deadline_ms,
                                last_bytes_remaining: None,
                                reason: RecallReason::SnapshotQuiesce,
                            };
                            let eff_deadline = effective_recall_deadline(
                                &recall,
                                job_id,
                                &state.pauses,
                                state.leader_grace_until_ms,
                            );
                            lease.recall = Some(recall);
                            scheduled.push((
                                eff_deadline,
                                RecallExpiryTarget::File {
                                    inode,
                                    job_id,
                                    epoch: lease.epoch,
                                },
                            ));
                        }
                    }
                }
                for (&dir_inode, dl) in &mut vol.dir_leases {
                    if dl.recall.is_none() {
                        let recall = RecallState {
                            issued_at_ms,
                            silence_deadline_ms,
                            last_bytes_remaining: None,
                            reason: RecallReason::SnapshotQuiesce,
                        };
                        let eff_deadline = effective_recall_deadline(
                            &recall,
                            dl.job_id,
                            &state.pauses,
                            state.leader_grace_until_ms,
                        );
                        dl.recall = Some(recall);
                        scheduled.push((
                            eff_deadline,
                            RecallExpiryTarget::Dir {
                                dir_inode,
                                epoch: dl.epoch,
                            },
                        ));
                    }
                }
            }
            for (deadline_ms, target) in scheduled {
                state.schedule_recall_expiry(deadline_ms, volume_id, target);
            }
            Ok(VolumeResponse::Unit)
        }
        LogCommand::CommitSnapshot {
            volume_id,
            snapshot_id,
            root_blob,
            log_index: snap_log_index,
            created_unix_ms,
        } => {
            let vol = state
                .volumes
                .get_mut(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            if is_replay {
                vol.recover_tree_root(store, root_blob, snap_log_index)?;
            }
            vol.quiescing = false;
            vol.next_snapshot_id = vol.next_snapshot_id.max(snapshot_id.saturating_add(1));
            vol.snapshots.push(SnapshotRecord {
                snapshot_id,
                root_blob,
                log_index: snap_log_index,
                created_unix_ms,
            });
            vol.dirty_shards.clear();
            vol.dirty_ops = 0;
            vol.unflushed_tail_blobs.clear();
            state.bump_root_set_epoch();
            Ok(VolumeResponse::Snapshot {
                snapshot_id,
                root_blob,
                log_index: snap_log_index,
            })
        }
        LogCommand::RootFlushed {
            volume_id,
            root_blob,
            log_index: flushed_idx,
        } => {
            let vol = state
                .volumes
                .get_mut(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            if is_replay {
                vol.recover_tree_root(store, root_blob, flushed_idx)?;
            }
            vol.dirty_shards.clear();
            vol.dirty_ops = 0;
            vol.unflushed_tail_blobs.clear();
            state.bump_root_set_epoch();
            Ok(VolumeResponse::Unit)
        }
        LogCommand::RevokeFileLease {
            volume_id,
            inode,
            job_id,
            epoch,
        } => {
            if let Some(vol) = state.volumes.get_mut(&volume_id)
                && let Some(leases) = vol.file_leases.get_mut(&inode)
                && leases.get(&job_id).is_some_and(|l| l.epoch == epoch)
            {
                leases.remove(&job_id);
                if leases.is_empty() {
                    vol.file_leases.remove(&inode);
                }
            }
            Ok(VolumeResponse::Unit)
        }
        LogCommand::RevokeDirLease {
            volume_id,
            dir_inode,
            epoch,
        } => {
            if let Some(vol) = state.volumes.get_mut(&volume_id)
                && vol
                    .dir_leases
                    .get(&dir_inode)
                    .is_some_and(|dl| dl.epoch == epoch)
            {
                vol.remove_dir_lease(dir_inode);
            }
            Ok(VolumeResponse::Unit)
        }
        LogCommand::LeaderChange {
            new_term: _,
            grace_until_ms,
        } => {
            state.leader_grace_until_ms = state.leader_grace_until_ms.max(grace_until_ms);
            Ok(VolumeResponse::Unit)
        }
        LogCommand::ApplyImport {
            volume_id,
            target_dir,
            now_unix_ms,
            files,
        } => {
            let vol = state
                .volumes
                .get_mut(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            let tail_len_before = vol.unflushed_tail_blobs.len();
            let response = apply_import(vol, target_dir, now_unix_ms, &files)?;
            if vol.unflushed_tail_blobs.len() != tail_len_before {
                state.bump_root_set_epoch();
            }
            Ok(response)
        }
        LogCommand::ExportMaterialized {
            rewritten_snapshots,
            materialized_extents,
        } => {
            let mut roots_changed = false;
            for (vid, sid, new_root) in rewritten_snapshots {
                if let Some(vol) = state.volumes.get_mut(&vid)
                    && let Some(snap) = vol.snapshots.iter_mut().find(|s| s.snapshot_id == sid)
                    && snap.root_blob != new_root
                {
                    snap.root_blob = new_root;
                    roots_changed = true;
                }
            }
            for m in materialized_extents {
                if let Some(vol) = state.volumes.get_mut(&m.volume_id) {
                    let tail_len_before = vol.unflushed_tail_blobs.len();
                    vol.record_backing_blobs(&m.new_backing);
                    if vol.unflushed_tail_blobs.len() != tail_len_before {
                        roots_changed = true;
                    }
                    if let Some(node) = vol.inodes.get_mut(&m.inode)
                        && let Some(ext) = node.extents.get_mut(&m.file_offset)
                    {
                        ext.backing = m.new_backing;
                        ext.version = ext.version.saturating_add(1);
                    }
                    vol.mark_dirty_inode(m.inode);
                }
            }
            if roots_changed {
                state.bump_root_set_epoch();
            }
            Ok(VolumeResponse::Unit)
        }
        LogCommand::PruneExpiredPauses { now_unix_ms } => {
            state.pauses.retain(|_, p| p.until_unix_ms > now_unix_ms);
            Ok(VolumeResponse::Unit)
        }
    }
}

fn apply_volume_mutation(
    vol: &mut VolumeState,
    job_id: JobId,
    now_ms: u64,
    recall_deadline_ms: u64,
    req: &VolumeRequest,
) -> Result<VolumeResponse, VolumeError> {
    match req {
        VolumeRequest::Create {
            parent,
            name,
            mode,
            uid,
            gid,
            exclusive,
        } => {
            validate_name(name)?;
            let parent_node = vol
                .inodes
                .get(parent)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {parent}")))?;
            if parent_node.attr.kind != FileKind::Directory {
                return Err(VolumeError::NotDir(*parent));
            }
            if let Some(&existing_ino) = parent_node.entries.get(name) {
                if *exclusive {
                    return Err(VolumeError::AlreadyExists(format!("{parent}/{name}")));
                }
                let existing = vol
                    .inodes
                    .get(&existing_ino)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {existing_ino}")))?;
                if existing.attr.kind == FileKind::Directory {
                    return Err(VolumeError::IsDir(existing_ino));
                }
                return Ok(VolumeResponse::Attr {
                    attr: existing.attr.clone(),
                });
            }

            vol.check_inode_quota(1)?;
            let (mapped_uid, mapped_gid) = vol.config.ownership.map_to_canonical(*uid, *gid)?;
            let ino = take_inode(&mut vol.next_inode)?;
            let attr = InodeAttr {
                symlink_target: None,
                inode: ino,
                parent: *parent,
                kind: FileKind::Regular,
                mode: *mode,
                uid: mapped_uid,
                gid: mapped_gid,
                size: 0,
                mtime_unix_ms: now_ms,
                atime_unix_ms: now_ms,
                nlink: 1,
            };
            vol.inodes.insert(
                ino,
                TreeInode {
                    attr: attr.clone(),
                    entries: BTreeMap::new(),
                    extents: BTreeMap::new(),
                },
            );
            let p = vol.inodes.get_mut(parent).expect("parent exists");
            p.entries.insert(name.clone(), ino);
            p.attr.mtime_unix_ms = now_ms;
            vol.used_inodes += 1;
            vol.mark_dirty_inode(*parent);
            vol.mark_dirty_inode(ino);
            Ok(VolumeResponse::Attr { attr })
        }
        VolumeRequest::Mkdir {
            parent,
            name,
            mode,
            uid,
            gid,
        }
        | VolumeRequest::Symlink {
            parent,
            name,
            mode,
            uid,
            gid,
            ..
        } => {
            let target = match req {
                VolumeRequest::Symlink { target, .. } => Some(target.as_slice()),
                _ => None,
            };
            let attr = vol.create_directory_or_symlink(
                *parent, name, *mode, *uid, *gid, now_ms, None, target,
            )?;
            Ok(VolumeResponse::Attr { attr })
        }
        VolumeRequest::Unlink {
            parent,
            name,
            is_dir,
        } => {
            validate_name(name)?;
            let child_ino = {
                let p = vol
                    .inodes
                    .get(parent)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {parent}")))?;
                if p.attr.kind != FileKind::Directory {
                    return Err(VolumeError::NotDir(*parent));
                }
                *p.entries
                    .get(name)
                    .ok_or_else(|| VolumeError::NotFound(format!("{parent}/{name}")))?
            };
            if child_ino == ROOT_INODE {
                return Err(VolumeError::InvalidArgument(
                    "cannot unlink root directory".into(),
                ));
            }
            let (kind, child_size, empty) = {
                let child = vol
                    .inodes
                    .get(&child_ino)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {child_ino}")))?;
                (child.attr.kind, child.attr.size, child.entries.is_empty())
            };
            if *is_dir {
                if kind != FileKind::Directory {
                    return Err(VolumeError::NotDir(child_ino));
                }
                if !empty {
                    return Err(VolumeError::NotEmpty(child_ino));
                }
            } else if kind == FileKind::Directory {
                return Err(VolumeError::IsDir(child_ino));
            }

            vol.return_inode_quota(child_size)?;
            if let Some(p) = vol.inodes.get_mut(parent) {
                p.entries.remove(name);
                if *is_dir {
                    p.attr.nlink = p.attr.nlink.saturating_sub(1);
                }
                p.attr.mtime_unix_ms = now_ms;
            }
            vol.inodes.remove(&child_ino);
            vol.file_leases.remove(&child_ino);
            vol.locks.remove(&child_ino);
            vol.remove_deleted_dir_lease(child_ino);
            vol.mark_dirty_inode(*parent);
            vol.mark_dirty_inode(child_ino);
            Ok(VolumeResponse::Unlinked {
                deleted_inode: child_ino,
            })
        }
        VolumeRequest::Rename {
            old_parent,
            old_name,
            new_parent,
            new_name,
        } => {
            validate_name(old_name)?;
            validate_name(new_name)?;
            let src_ino = {
                let op = vol
                    .inodes
                    .get(old_parent)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {old_parent}")))?;
                if op.attr.kind != FileKind::Directory {
                    return Err(VolumeError::NotDir(*old_parent));
                }
                *op.entries
                    .get(old_name)
                    .ok_or_else(|| VolumeError::NotFound(format!("{old_parent}/{old_name}")))?
            };
            let dst_existing = {
                let np = vol
                    .inodes
                    .get(new_parent)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {new_parent}")))?;
                if np.attr.kind != FileKind::Directory {
                    return Err(VolumeError::NotDir(*new_parent));
                }
                np.entries.get(new_name).copied()
            };

            if (old_parent == new_parent && old_name == new_name) || dst_existing == Some(src_ino) {
                let attr = vol
                    .inodes
                    .get(&src_ino)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {src_ino}")))?
                    .attr
                    .clone();
                return Ok(VolumeResponse::Renamed {
                    attr,
                    replaced_inode: None,
                });
            }

            let src_kind = vol
                .inodes
                .get(&src_ino)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {src_ino}")))?
                .attr
                .kind;

            // Ancestor loop check when moving a directory: walk up from `new_parent` to `ROOT_INODE`.
            if src_kind == FileKind::Directory {
                let mut cur = *new_parent;
                loop {
                    if cur == src_ino {
                        return Err(VolumeError::LoopDetected {
                            src: src_ino,
                            dst_parent: *new_parent,
                        });
                    }
                    if cur == ROOT_INODE {
                        break;
                    }
                    cur = vol
                        .inodes
                        .get(&cur)
                        .ok_or_else(|| VolumeError::NotFound(format!("inode {cur}")))?
                        .attr
                        .parent;
                }
            }

            // Validate replacement compatibility if destination already exists.
            if let Some(dst_ino) = dst_existing {
                let dst_node = vol
                    .inodes
                    .get(&dst_ino)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {dst_ino}")))?;
                if src_kind == FileKind::Directory {
                    if dst_node.attr.kind != FileKind::Directory {
                        return Err(VolumeError::NotDir(dst_ino));
                    }
                    if !dst_node.entries.is_empty() {
                        return Err(VolumeError::NotEmpty(dst_ino));
                    }
                } else if dst_node.attr.kind == FileKind::Directory {
                    return Err(VolumeError::IsDir(dst_ino));
                }
            }

            // Apply atomic cross-directory rename.
            if let Some(dst_ino) = dst_existing {
                let removed_size = vol.inodes.get(&dst_ino).map_or(0, |n| n.attr.size);
                vol.return_inode_quota(removed_size)?;
                vol.inodes.remove(&dst_ino);
                vol.file_leases.remove(&dst_ino);
                vol.locks.remove(&dst_ino);
                vol.remove_deleted_dir_lease(dst_ino);
                vol.mark_dirty_inode(dst_ino);
            }

            if src_kind == FileKind::Directory {
                let old_owner = vol.dir_lease_owner_by_inode.get(old_parent).copied();
                let new_owner = vol.dir_lease_owner_by_inode.get(new_parent).copied();
                if old_owner != new_owner
                    && let Some(old_root) = old_owner
                {
                    vol.detach_dir_subtree_from_lease(src_ino, old_root);
                }
            }

            if let Some(op) = vol.inodes.get_mut(old_parent) {
                op.entries.remove(old_name);
                if src_kind == FileKind::Directory
                    && (old_parent != new_parent || dst_existing.is_some())
                {
                    op.attr.nlink = op.attr.nlink.saturating_sub(1);
                }
                op.attr.mtime_unix_ms = now_ms;
            }
            if let Some(np) = vol.inodes.get_mut(new_parent) {
                np.entries.insert(new_name.clone(), src_ino);
                if src_kind == FileKind::Directory
                    && old_parent != new_parent
                    && dst_existing.is_none()
                {
                    np.attr.nlink = np.attr.nlink.saturating_add(1);
                }
                np.attr.mtime_unix_ms = now_ms;
            }
            let attr = {
                let src = vol
                    .inodes
                    .get_mut(&src_ino)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {src_ino}")))?;
                src.attr.parent = *new_parent;
                src.attr.clone()
            };

            vol.mark_dirty_inode(*old_parent);
            vol.mark_dirty_inode(*new_parent);
            vol.mark_dirty_inode(src_ino);
            Ok(VolumeResponse::Renamed {
                attr,
                replaced_inode: dst_existing,
            })
        }
        VolumeRequest::Setattr {
            inode,
            mode,
            uid,
            gid,
            size,
            mtime_unix_ms,
            atime_unix_ms,
        } => {
            let ownership = vol.config.ownership;
            let (old_size, kind) = {
                let node = vol
                    .inodes
                    .get(inode)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
                (node.attr.size, node.attr.kind)
            };

            if kind == FileKind::Symlink && (mode.is_some() || size.is_some()) {
                return Err(VolumeError::InvalidArgument(
                    "cannot set symlink mode or size".into(),
                ));
            }
            if let Some(new_size) = *size {
                if kind != FileKind::Regular {
                    return Err(VolumeError::IsDir(*inode));
                }
                if new_size > old_size {
                    vol.check_byte_quota(new_size - old_size)?;
                }
            }

            let new_uid = match *uid {
                Some(u) => Some(ownership.map_to_canonical(u, 0)?.0),
                None => None,
            };
            let new_gid = match *gid {
                Some(g) => Some(ownership.map_to_canonical(0, g)?.1),
                None => None,
            };

            let node = vol.inodes.get_mut(inode).expect("inode exists");
            if let Some(m) = *mode {
                node.attr.mode = m;
            }
            if let Some(mu) = new_uid {
                node.attr.uid = mu;
            }
            if let Some(mg) = new_gid {
                node.attr.gid = mg;
            }
            if let Some(mt) = *mtime_unix_ms {
                node.attr.mtime_unix_ms = mt;
            }
            if let Some(at) = *atime_unix_ms {
                node.attr.atime_unix_ms = at;
            }
            if let Some(new_size) = *size {
                if new_size < old_size {
                    truncate_extents(&mut node.extents, new_size)?;
                    node.attr.size = new_size;
                    vol.used_bytes = vol.used_bytes.saturating_sub(old_size - new_size);
                } else if new_size > old_size {
                    node.attr.size = new_size;
                    vol.used_bytes = vol.used_bytes.saturating_add(new_size - old_size);
                }
            }
            let attr = vol.inodes[inode].attr.clone();
            vol.mark_dirty_inode(*inode);
            Ok(VolumeResponse::Attr { attr })
        }
        VolumeRequest::Truncate {
            inode,
            new_size,
            lease_epoch,
            mtime_unix_ms,
        } => {
            if let Some(ep) = *lease_epoch {
                let expected = vol
                    .file_leases
                    .get(inode)
                    .and_then(|m| m.get(&job_id))
                    .map(|l| l.epoch);
                if expected != Some(ep) {
                    return Err(VolumeError::StaleLeaseEpoch {
                        inode: *inode,
                        expected,
                        provided: ep,
                    });
                }
            }
            let old_size = {
                let node = vol
                    .inodes
                    .get(inode)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
                if node.attr.kind != FileKind::Regular {
                    return Err(VolumeError::IsDir(*inode));
                }
                node.attr.size
            };
            if *new_size > old_size {
                vol.check_byte_quota(*new_size - old_size)?;
            }
            let node = vol.inodes.get_mut(inode).expect("inode exists");
            if *new_size < old_size {
                truncate_extents(&mut node.extents, *new_size)?;
                node.attr.size = *new_size;
                node.attr.mtime_unix_ms = *mtime_unix_ms;
                vol.used_bytes = vol.used_bytes.saturating_sub(old_size - *new_size);
            } else {
                node.attr.size = *new_size;
                node.attr.mtime_unix_ms = *mtime_unix_ms;
                vol.used_bytes = vol.used_bytes.saturating_add(*new_size - old_size);
            }
            let attr = vol.inodes[inode].attr.clone();
            vol.mark_dirty_inode(*inode);
            Ok(VolumeResponse::Attr { attr })
        }
        VolumeRequest::AcquireLease { inode, mode } => {
            let node = vol
                .inodes
                .get(inode)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
            if node.attr.kind != FileKind::Regular {
                return Err(VolumeError::IsDir(*inode));
            }
            let size = node.attr.size;
            let (extents, has_more_extents) =
                pack_extent_page(node.extents.values(), DEFAULT_EXTENT_PAGE_BYTES);

            // Check if caller already holds a compatible lease.
            if let Some(existing) = vol.file_leases.get(inode).and_then(|m| m.get(&job_id))
                && existing.mode == *mode
            {
                return Ok(VolumeResponse::LeaseGranted {
                    epoch: existing.epoch,
                    size,
                    extents,
                    has_more_extents,
                });
            }

            let epoch = vol.alloc_lease_epoch();
            vol.file_leases.entry(*inode).or_default().insert(
                job_id,
                FileLeaseState {
                    job_id,
                    mode: *mode,
                    epoch,
                    recall: None,
                },
            );
            Ok(VolumeResponse::LeaseGranted {
                epoch,
                size,
                extents,
                has_more_extents,
            })
        }
        VolumeRequest::ReleaseLease { inode, epoch } => {
            let expected = vol
                .file_leases
                .get(inode)
                .and_then(|m| m.get(&job_id))
                .map(|l| l.epoch);
            if expected != Some(*epoch) {
                return Err(VolumeError::StaleLeaseEpoch {
                    inode: *inode,
                    expected,
                    provided: *epoch,
                });
            }
            if let Some(leases) = vol.file_leases.get_mut(inode) {
                leases.remove(&job_id);
                if leases.is_empty() {
                    vol.file_leases.remove(inode);
                }
            }
            Ok(VolumeResponse::Unit)
        }
        VolumeRequest::Publish {
            inode,
            lease_epoch,
            deltas,
            mtime_unix_ms,
            expected_base_versions,
        } => {
            // Strictly fence stale or revoked lease epochs.
            let expected_epoch = vol
                .file_leases
                .get(inode)
                .and_then(|m| m.get(&job_id))
                .map(|l| l.epoch);
            if expected_epoch != Some(*lease_epoch) {
                return Err(VolumeError::StaleLeaseEpoch {
                    inode: *inode,
                    expected: expected_epoch,
                    provided: *lease_epoch,
                });
            }

            let node = vol
                .inodes
                .get(inode)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
            if node.attr.kind != FileKind::Regular {
                return Err(VolumeError::IsDir(*inode));
            }

            // Validate optional optimistic base extent versions (`B:F14.4`).
            if let Some(expected_vers) = expected_base_versions {
                for &(offset, expected_ver) in expected_vers {
                    let actual_ver = extent_version_at(&node.extents, offset);
                    if actual_ver != expected_ver {
                        return Err(VolumeError::ExtentVersionConflict {
                            inode: *inode,
                            file_offset: offset,
                            expected: expected_ver,
                            actual: actual_ver,
                        });
                    }
                }
            }

            // Validate all deltas and compute monotonic new size before mutating.
            let old_size = node.attr.size;
            let mut max_end = old_size;
            for delta in deltas {
                validate_extent_delta(delta)?;
                max_end = max_end.max(delta.file_offset + delta.len);
            }
            if max_end > old_size {
                vol.check_byte_quota(max_end - old_size)?;
            }

            // Apply atomically onto a clone of the extent map first so any alignment conflict
            // leaves the inode untouched.
            let mut next_extents = vol.inodes[inode].extents.clone();
            let mut committed_versions = Vec::with_capacity(deltas.len());
            for delta in deltas {
                let (off, ver) = apply_extent_delta(&mut next_extents, delta.clone())?;
                committed_versions.push((off, ver));
            }

            for delta in deltas {
                vol.record_backing_blobs(&delta.backing);
            }

            let node_mut = vol.inodes.get_mut(inode).expect("inode exists");
            node_mut.extents = next_extents;
            // Monotonic size raise: Publish NEVER shrinks file size (`B:F14.4`).
            node_mut.attr.size = node_mut.attr.size.max(max_end);
            node_mut.attr.mtime_unix_ms = (*mtime_unix_ms).max(node_mut.attr.mtime_unix_ms);
            let new_size = node_mut.attr.size;
            if new_size > old_size {
                vol.used_bytes = vol.used_bytes.saturating_add(new_size - old_size);
            }
            vol.mark_dirty_inode(*inode);

            Ok(VolumeResponse::Publish {
                new_size,
                committed_versions,
            })
        }
        VolumeRequest::Lock {
            inode,
            owner,
            kind,
            start,
            len,
        } => {
            let node = vol
                .inodes
                .get(inode)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
            if node.attr.kind != FileKind::Regular {
                return Err(VolumeError::IsDir(*inode));
            }
            let revalidated_size = node.attr.size;
            let (extent_versions, extent_versions_truncated) =
                if node.extents.len() <= MAX_LOCK_EXTENT_VERSIONS {
                    (
                        node.extents
                            .values()
                            .map(|e| (e.file_offset, e.version))
                            .collect(),
                        false,
                    )
                } else {
                    (Vec::new(), true)
                };

            let (lo, hi) = lock_range_inclusive(*start, *len);
            let key = (job_id, *owner);
            let inode_locks = vol.locks.entry(*inode).or_default();

            if has_lock_conflict(inode_locks, key, *kind, lo, hi) {
                return Ok(VolumeResponse::Lock {
                    result: LockResult::Contended,
                    revalidated_size,
                    extent_versions,
                    extent_versions_truncated,
                });
            }

            let owner_intervals = inode_locks.entry(key).or_default();
            apply_owner_lock(owner_intervals, *kind, lo, hi);
            if owner_intervals.is_empty() {
                inode_locks.remove(&key);
            }
            if inode_locks.is_empty() {
                vol.locks.remove(inode);
            }

            Ok(VolumeResponse::Lock {
                result: LockResult::Acquired,
                revalidated_size,
                extent_versions,
                extent_versions_truncated,
            })
        }
        VolumeRequest::HandoverLocks {
            inode,
            lease_epoch,
            locks,
        } => {
            let lease_ok = vol
                .file_leases
                .get(inode)
                .and_then(|m| m.get(&job_id))
                .is_some_and(|l| l.mode == LeaseMode::Exclusive && l.epoch == *lease_epoch);
            if !lease_ok {
                let expected = vol
                    .file_leases
                    .get(inode)
                    .and_then(|m| m.get(&job_id))
                    .map(|l| l.epoch);
                return Err(VolumeError::StaleLeaseEpoch {
                    inode: *inode,
                    expected,
                    provided: *lease_epoch,
                });
            }

            // Replace any prior locks held by `job_id` on `inode` with the handed-over set.
            let inode_locks = vol.locks.entry(*inode).or_default();
            inode_locks.retain(|&(j, _), _| j != job_id);
            for l in locks {
                if l.kind == LockKind::Unlock {
                    continue;
                }
                let (lo, hi) = lock_range_inclusive(l.start, l.len);
                let intervals = inode_locks.entry((job_id, l.owner)).or_default();
                apply_owner_lock(intervals, l.kind, lo, hi);
            }
            if inode_locks.is_empty() {
                vol.locks.remove(inode);
            }
            Ok(VolumeResponse::Unit)
        }
        VolumeRequest::AcquireDirLease {
            dir_inode,
            reserved_ino_count,
        } => {
            let node = vol
                .inodes
                .get(dir_inode)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {dir_inode}")))?;
            if node.attr.kind != FileKind::Directory {
                return Err(VolumeError::NotDir(*dir_inode));
            }
            if *reserved_ino_count == 0 {
                return Err(VolumeError::InvalidArgument(
                    "reserved_ino_count must be > 0".into(),
                ));
            }

            // If caller already holds a dir lease on `dir_inode`, return it idempotently.
            if let Some(existing) = vol.dir_leases.get(dir_inode)
                && existing.job_id == job_id
            {
                return Ok(VolumeResponse::DirLeaseGranted {
                    ownership: vol.config.ownership,
                    epoch: existing.epoch,
                    ino_start: existing.ino_start,
                    ino_count: existing.ino_count,
                });
            }

            let epoch = vol.alloc_lease_epoch();
            let ino_start = vol.next_inode;
            vol.next_inode = vol
                .next_inode
                .checked_add(u64::from(*reserved_ino_count))
                .ok_or_else(|| VolumeError::InvalidArgument("inode space exhausted".into()))?;

            vol.dir_leases.insert(
                *dir_inode,
                DirLeaseState {
                    dir_inode: *dir_inode,
                    job_id,
                    epoch,
                    ino_start,
                    ino_count: *reserved_ino_count,
                    used_inodes: BTreeSet::new(),
                    nested_dirs: BTreeSet::new(),
                    granted_at_ms: now_ms,
                    recall: None,
                },
            );
            vol.dir_lease_owner_by_inode.insert(*dir_inode, *dir_inode);

            Ok(VolumeResponse::DirLeaseGranted {
                ownership: vol.config.ownership,
                epoch,
                ino_start,
                ino_count: *reserved_ino_count,
            })
        }
        VolumeRequest::ReleaseDirLease { dir_inode, epoch } => {
            let expected = vol
                .dir_leases
                .get(dir_inode)
                .filter(|dl| dl.job_id == job_id)
                .map(|dl| dl.epoch);
            if expected != Some(*epoch) {
                return Err(VolumeError::StaleLeaseEpoch {
                    inode: *dir_inode,
                    expected,
                    provided: *epoch,
                });
            }
            vol.remove_dir_lease(*dir_inode);
            Ok(VolumeResponse::Unit)
        }
        VolumeRequest::PublishDirBatch {
            dir_inode,
            epoch,
            ops,
        } => {
            let expected = vol
                .dir_leases
                .get(dir_inode)
                .filter(|dl| dl.job_id == job_id)
                .map(|dl| dl.epoch);
            if expected != Some(*epoch) {
                return Err(VolumeError::StaleLeaseEpoch {
                    inode: *dir_inode,
                    expected,
                    provided: *epoch,
                });
            }

            let ownership = vol.config.ownership;
            let mut applied = 0u32;

            for op in ops {
                match op {
                    DirBatchOp::CreateFile {
                        parent,
                        inode,
                        name,
                        mode,
                        uid,
                        gid,
                        extents,
                        size,
                        mtime_unix_ms,
                    } => {
                        validate_name(name)?;
                        {
                            let dl = vol.dir_leases.get(dir_inode).expect("lease validated");
                            let parent_allowed =
                                *parent == *dir_inode || dl.nested_dirs.contains(parent);
                            if !parent_allowed {
                                return Err(VolumeError::PermissionDenied(format!(
                                    "parent inode {parent} is not covered by dir lease {dir_inode}"
                                )));
                            }
                            let range_end = dl.ino_start + u64::from(dl.ino_count);
                            if *inode < dl.ino_start || *inode >= range_end {
                                return Err(VolumeError::PermissionDenied(format!(
                                    "inode {inode} outside reserved dir lease range [{}..{range_end})",
                                    dl.ino_start
                                )));
                            }
                            if dl.used_inodes.contains(inode) || vol.inodes.contains_key(inode) {
                                return Err(VolumeError::AlreadyExists(format!(
                                    "reserved inode {inode} already in use"
                                )));
                            }
                        }

                        let p = vol
                            .inodes
                            .get(parent)
                            .ok_or_else(|| VolumeError::NotFound(format!("inode {parent}")))?;
                        if p.attr.kind != FileKind::Directory {
                            return Err(VolumeError::NotDir(*parent));
                        }
                        if p.entries.contains_key(name) {
                            return Err(VolumeError::AlreadyExists(format!("{parent}/{name}")));
                        }

                        let mut max_end = *size;
                        for d in extents {
                            validate_extent_delta(d)?;
                            max_end = max_end.max(d.file_offset + d.len);
                        }
                        vol.check_inode_quota(1)?;
                        vol.check_byte_quota(max_end)?;

                        let (mapped_uid, mapped_gid) = ownership.map_to_canonical(*uid, *gid)?;
                        let mut ext_map = BTreeMap::new();
                        for d in extents {
                            vol.record_backing_blobs(&d.backing);
                            apply_extent_delta(&mut ext_map, d.clone())?;
                        }

                        vol.inodes.insert(
                            *inode,
                            TreeInode {
                                attr: InodeAttr {
                                    symlink_target: None,
                                    inode: *inode,
                                    parent: *parent,
                                    kind: FileKind::Regular,
                                    mode: *mode,
                                    uid: mapped_uid,
                                    gid: mapped_gid,
                                    size: max_end,
                                    mtime_unix_ms: *mtime_unix_ms,
                                    atime_unix_ms: *mtime_unix_ms,
                                    nlink: 1,
                                },
                                entries: BTreeMap::new(),
                                extents: ext_map,
                            },
                        );
                        if let Some(p_mut) = vol.inodes.get_mut(parent) {
                            p_mut.entries.insert(name.clone(), *inode);
                            p_mut.attr.mtime_unix_ms = *mtime_unix_ms;
                        }
                        if let Some(dl) = vol.dir_leases.get_mut(dir_inode) {
                            dl.used_inodes.insert(*inode);
                        }
                        vol.used_inodes += 1;
                        vol.used_bytes = vol.used_bytes.saturating_add(max_end);
                        vol.mark_dirty_inode(*parent);
                        vol.mark_dirty_inode(*inode);
                        applied += 1;
                    }
                    DirBatchOp::Mkdir {
                        parent,
                        inode,
                        name,
                        mode,
                        uid,
                        gid,
                        mtime_unix_ms,
                    }
                    | DirBatchOp::Symlink {
                        parent,
                        inode,
                        name,
                        mode,
                        uid,
                        gid,
                        mtime_unix_ms,
                        ..
                    } => {
                        {
                            let dl = vol.dir_leases.get(dir_inode).expect("lease validated");
                            let parent_allowed =
                                *parent == *dir_inode || dl.nested_dirs.contains(parent);
                            if !parent_allowed {
                                return Err(VolumeError::PermissionDenied(format!(
                                    "parent inode {parent} is not covered by dir lease {dir_inode}"
                                )));
                            }
                            let range_end = dl.ino_start + u64::from(dl.ino_count);
                            if *inode < dl.ino_start || *inode >= range_end {
                                return Err(VolumeError::PermissionDenied(format!(
                                    "inode {inode} outside reserved dir lease range [{}..{range_end})",
                                    dl.ino_start
                                )));
                            }
                            if dl.used_inodes.contains(inode) || vol.inodes.contains_key(inode) {
                                return Err(VolumeError::AlreadyExists(format!(
                                    "reserved inode {inode} already in use"
                                )));
                            }
                        }

                        let target = match op {
                            DirBatchOp::Symlink { target, .. } => Some(target.as_slice()),
                            _ => None,
                        };
                        vol.create_directory_or_symlink(
                            *parent,
                            name,
                            *mode,
                            *uid,
                            *gid,
                            *mtime_unix_ms,
                            Some(*inode),
                            target,
                        )?;
                        let dl = vol.dir_leases.get_mut(dir_inode).expect("lease validated");
                        dl.used_inodes.insert(*inode);
                        if target.is_none() {
                            dl.nested_dirs.insert(*inode);
                            vol.dir_lease_owner_by_inode.insert(*inode, *dir_inode);
                        }
                        applied += 1;
                    }
                    DirBatchOp::Unlink {
                        parent,
                        name,
                        is_dir,
                    } => {
                        validate_name(name)?;
                        {
                            let dl = vol.dir_leases.get(dir_inode).expect("lease validated");
                            let parent_allowed =
                                *parent == *dir_inode || dl.nested_dirs.contains(parent);
                            if !parent_allowed {
                                return Err(VolumeError::PermissionDenied(format!(
                                    "parent inode {parent} is not covered by dir lease {dir_inode}"
                                )));
                            }
                        }
                        let child_ino = {
                            let p = vol
                                .inodes
                                .get(parent)
                                .ok_or_else(|| VolumeError::NotFound(format!("inode {parent}")))?;
                            *p.entries
                                .get(name)
                                .ok_or_else(|| VolumeError::NotFound(format!("{parent}/{name}")))?
                        };
                        let (kind, size, empty) = {
                            let c = vol.inodes.get(&child_ino).ok_or_else(|| {
                                VolumeError::NotFound(format!("inode {child_ino}"))
                            })?;
                            (c.attr.kind, c.attr.size, c.entries.is_empty())
                        };
                        if *is_dir {
                            if kind != FileKind::Directory {
                                return Err(VolumeError::NotDir(child_ino));
                            }
                            if !empty {
                                return Err(VolumeError::NotEmpty(child_ino));
                            }
                        } else if kind == FileKind::Directory {
                            return Err(VolumeError::IsDir(child_ino));
                        }
                        vol.return_inode_quota(size)?;
                        if let Some(p_mut) = vol.inodes.get_mut(parent) {
                            p_mut.entries.remove(name);
                            if *is_dir {
                                p_mut.attr.nlink = p_mut.attr.nlink.saturating_sub(1);
                            }
                            p_mut.attr.mtime_unix_ms = now_ms;
                        }
                        vol.inodes.remove(&child_ino);
                        vol.file_leases.remove(&child_ino);
                        vol.locks.remove(&child_ino);
                        vol.remove_deleted_dir_lease(child_ino);
                        vol.mark_dirty_inode(*parent);
                        vol.mark_dirty_inode(child_ino);
                        applied += 1;
                    }
                    DirBatchOp::Setattr {
                        inode,
                        mode,
                        uid,
                        gid,
                        mtime_unix_ms,
                    } => {
                        let parent = {
                            let n = vol
                                .inodes
                                .get(inode)
                                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
                            n.attr.parent
                        };
                        {
                            let dl = vol.dir_leases.get(dir_inode).expect("lease validated");
                            let covered = *inode == *dir_inode
                                || dl.nested_dirs.contains(inode)
                                || parent == *dir_inode
                                || dl.nested_dirs.contains(&parent);
                            if !covered {
                                return Err(VolumeError::PermissionDenied(format!(
                                    "inode {inode} is not covered by dir lease {dir_inode}"
                                )));
                            }
                        }
                        let new_uid = match *uid {
                            Some(u) => Some(ownership.map_to_canonical(u, 0)?.0),
                            None => None,
                        };
                        let new_gid = match *gid {
                            Some(g) => Some(ownership.map_to_canonical(0, g)?.1),
                            None => None,
                        };
                        let n = vol.inodes.get_mut(inode).expect("inode exists");
                        if mode.is_some() && n.attr.kind == FileKind::Symlink {
                            return Err(VolumeError::InvalidArgument(
                                "cannot set symlink mode".into(),
                            ));
                        }
                        if let Some(m) = *mode {
                            n.attr.mode = m;
                        }
                        if let Some(mu) = new_uid {
                            n.attr.uid = mu;
                        }
                        if let Some(mg) = new_gid {
                            n.attr.gid = mg;
                        }
                        if let Some(mt) = *mtime_unix_ms {
                            n.attr.mtime_unix_ms = mt;
                        }
                        vol.mark_dirty_inode(*inode);
                        applied += 1;
                    }
                }
            }

            Ok(VolumeResponse::PublishDirBatch { applied })
        }
        VolumeRequest::ReportRecallProgress {
            inode,
            epoch,
            bytes_remaining,
        } => {
            let new_deadline = recall_deadline_ms;

            // Check file lease recall first.
            if let Some(lease) = vol
                .file_leases
                .get_mut(inode)
                .and_then(|m| m.get_mut(&job_id))
                && lease.epoch == *epoch
            {
                if let Some(recall) = &mut lease.recall
                    && recall
                        .last_bytes_remaining
                        .is_none_or(|prev| *bytes_remaining < prev || *bytes_remaining == 0)
                {
                    recall.silence_deadline_ms = recall.silence_deadline_ms.max(new_deadline);
                    recall.last_bytes_remaining = Some(*bytes_remaining);
                }
                return Ok(VolumeResponse::Unit);
            }

            // Otherwise check directory lease recall.
            if let Some(dl) = vol.dir_leases.get_mut(inode)
                && dl.job_id == job_id
                && dl.epoch == *epoch
            {
                if let Some(recall) = &mut dl.recall
                    && recall
                        .last_bytes_remaining
                        .is_none_or(|prev| *bytes_remaining < prev || *bytes_remaining == 0)
                {
                    recall.silence_deadline_ms = recall.silence_deadline_ms.max(new_deadline);
                    recall.last_bytes_remaining = Some(*bytes_remaining);
                }
                return Ok(VolumeResponse::Unit);
            }

            Err(VolumeError::StaleLeaseEpoch {
                inode: *inode,
                expected: None,
                provided: *epoch,
            })
        }
        VolumeRequest::CompactInode {
            inode,
            replacements,
        } => {
            let node_kind = vol
                .inodes
                .get(inode)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?
                .attr
                .kind;
            if node_kind != FileKind::Regular {
                return Err(VolumeError::IsDir(*inode));
            }

            let mut swapped_offsets = Vec::new();
            let mut skipped_offsets = Vec::new();
            let mut new_blobs = Vec::new();

            {
                let node = vol.inodes.get_mut(inode).expect("inode exists");
                for swap in replacements {
                    if !swap.file_offset.is_multiple_of(EXTENT_ALIGN)
                        || swap.len == 0
                        || swap.new_backing.byte_len() != swap.len
                        || swap.expected_versions.is_empty()
                    {
                        return Err(VolumeError::InvalidArgument(format!(
                            "invalid CompactSwap at offset {}",
                            swap.file_offset
                        )));
                    }
                    let Some(s_end) = swap.file_offset.checked_add(swap.len) else {
                        return Err(VolumeError::InvalidArgument(
                            "CompactSwap range overflow".into(),
                        ));
                    };

                    if s_end > node.attr.size {
                        skipped_offsets.push(swap.file_offset);
                        continue;
                    }

                    // Collect all existing extents overlapping `[swap.file_offset, s_end)`.
                    let overlapping: Vec<&Extent> = node
                        .extents
                        .values()
                        .filter(|e| {
                            e.file_offset < s_end && e.file_offset + e.len > swap.file_offset
                        })
                        .collect();

                    let matches = overlapping.len() == swap.expected_versions.len()
                        && overlapping.iter().all(|e| {
                            e.file_offset >= swap.file_offset && e.file_offset + e.len <= s_end
                        })
                        && swap.expected_versions.iter().all(|&(exp_off, exp_ver)| {
                            node.extents
                                .get(&exp_off)
                                .is_some_and(|e| e.version == exp_ver)
                        });

                    if !matches {
                        skipped_offsets.push(swap.file_offset);
                        continue;
                    }

                    let mut max_ver = 0u64;
                    let keys: Vec<u64> = overlapping.iter().map(|e| e.file_offset).collect();
                    for k in keys {
                        if let Some(old) = node.extents.remove(&k) {
                            max_ver = max_ver.max(old.version);
                        }
                    }

                    if let ExtentBacking::Blob(slice) = &swap.new_backing {
                        new_blobs.push(slice.blob_id);
                    }
                    node.extents.insert(
                        swap.file_offset,
                        Extent {
                            file_offset: swap.file_offset,
                            len: swap.len,
                            backing: swap.new_backing.clone(),
                            version: max_ver.saturating_add(1),
                        },
                    );
                    swapped_offsets.push(swap.file_offset);
                }
            }

            for b in new_blobs {
                vol.unflushed_tail_blobs.insert(b);
            }
            if !swapped_offsets.is_empty() {
                vol.mark_dirty_inode(*inode);
            }

            Ok(VolumeResponse::Compact {
                swapped_offsets,
                skipped_offsets,
            })
        }
        other => Err(VolumeError::InvalidArgument(format!(
            "unsupported session mutation request: {other:?}"
        ))),
    }
}

/// Magic bytes prefixing canonical CRC32C-verified `rvisor-infra-volume` Raft snapshots (`"RVVR"`).
pub const VOLUME_RAFT_SNAPSHOT_MAGIC: [u8; 4] = *b"RVVR";

/// Current wire version for [`VOLUME_RAFT_SNAPSHOT_MAGIC`] state-machine snapshots.
pub const VOLUME_RAFT_SNAPSHOT_VERSION: u16 = 7;

const SNAPSHOT_MIN_BYTES: usize = 4 + 2 + 8 + 8 + 4;
const MAX_SNAPSHOT_SYNC_RETRIES: usize = 8;

fn load_recovery_tree(
    store: &dyn BlobStore,
    root: BlobId,
) -> Result<Option<CowVolumeTree>, VolumeError> {
    match VolumeTreeSnapshot::load(store, root) {
        Ok((_, cow)) => Ok(Some(cow)),
        Err(err @ VolumeError::Wire(WireError::UnsupportedVersion(_))) => Err(err),
        Err(_) => Ok(None),
    }
}

fn hydrate_cow_trees_from_store(
    state: &mut ServiceState,
    store: &dyn BlobStore,
) -> Result<(), VolumeError> {
    for vol in state.volumes.values_mut() {
        if vol.cow_tree.committed_root.is_zero() {
            continue;
        }
        match load_recovery_tree(store, vol.cow_tree.committed_root)? {
            Some(cow) => {
                vol.cow_tree = cow;
            }
            None => {
                // Fail-safe: mark every live inode's shard dirty and clear any partial shard
                // table so a subsequent `flush_volume` emits a complete tree instead of silently
                // dropping unchanged shards.
                vol.cow_tree.shard_blobs.clear();
                for &ino in vol.inodes.keys() {
                    vol.dirty_shards.insert(shard_for_inode(ino));
                }
            }
        }
    }
    Ok(())
}

fn load_service_state_from_log(
    store: &dyn BlobStore,
    log: &dyn VolumeLog,
) -> Result<ServiceState, VolumeError> {
    let mut last_base_idx = 0u64;
    for _attempt in 0..MAX_SNAPSHOT_SYNC_RETRIES {
        if let Some(msg) = log.fatal_error() {
            return Err(VolumeError::CorruptLog(msg));
        }
        let (mut state, base_idx) = match log.state_snapshot()? {
            Some((snap_idx, snap_bytes)) if snap_idx > 0 => {
                let (decoded_idx, _term, mut restored) = decode_service_snapshot(&snap_bytes)?;
                if decoded_idx != snap_idx {
                    return Err(VolumeError::CorruptLog(format!(
                        "volume snapshot applied_index {decoded_idx} != provider index {snap_idx}"
                    )));
                }
                hydrate_cow_trees_from_store(&mut restored, store)?;
                (restored, snap_idx)
            }
            _ => (ServiceState::new(), 0),
        };
        last_base_idx = base_idx;

        let entries = log.replay_from(base_idx.saturating_add(1))?;
        let compacted = log.compacted_up_to();
        if let Some(msg) = log.fatal_error() {
            return Err(VolumeError::CorruptLog(msg));
        }
        if compacted > base_idx {
            // Compaction raced ahead of `base_idx` before `replay_from` completed; retry from
            // a fresher snapshot (or fail closed if stateless).
            continue;
        }
        for entry in entries {
            if entry.index <= state.last_applied_index {
                continue;
            }
            let cmd = LogCommand::decode(&entry.payload)?;
            apply_log_command(&mut state, store, entry.index, cmd, true)?;
            state.last_applied_index = entry.index;
        }
        if let Some(msg) = log.fatal_error() {
            return Err(VolumeError::CorruptLog(msg));
        }
        return Ok(state);
    }

    if let Some(msg) = log.fatal_error() {
        return Err(VolumeError::CorruptLog(msg));
    }
    let compacted = log.compacted_up_to();
    Err(VolumeError::CorruptLog(format!(
        "volume log compacted up to {compacted} past base index {last_base_idx} without a covering state snapshot"
    )))
}

fn encode_recall_state(w: &mut BinWriter, r: &Option<RecallState>) {
    match r {
        None => w.put_u8(0),
        Some(rs) => {
            w.put_u8(1);
            w.put_u64(rs.issued_at_ms);
            w.put_u64(rs.silence_deadline_ms);
            w.put_opt_u64(rs.last_bytes_remaining);
            w.put_u8(rs.reason as u8);
        }
    }
}

fn decode_recall_state(r: &mut BinReader<'_>) -> Result<Option<RecallState>, WireError> {
    match r.get_u8()? {
        0 => Ok(None),
        1 => Ok(Some(RecallState {
            issued_at_ms: r.get_u64()?,
            silence_deadline_ms: r.get_u64()?,
            last_bytes_remaining: r.get_opt_u64()?,
            reason: RecallReason::from_u8(r.get_u8()?)?,
        })),
        v => Err(WireError::InvalidDiscriminant {
            field: "recall_state",
            value: u64::from(v),
        }),
    }
}

fn encode_service_snapshot(
    state: &ServiceState,
    applied_index: u64,
    applied_term: LeaderTerm,
) -> Result<Vec<u8>, VolumeError> {
    let mut w = BinWriter::new();
    for b in VOLUME_RAFT_SNAPSHOT_MAGIC {
        w.put_u8(b);
    }
    w.put_u16(VOLUME_RAFT_SNAPSHOT_VERSION);
    w.put_u64(applied_index);
    w.put_u64(applied_term.0);

    w.put_u64(state.next_session_id);
    w.put_u64(state.leader_grace_until_ms);
    w.put_u64(state.root_set_epoch);

    w.put_len(state.volumes.len())?;
    for (&vol_id, vol) in &state.volumes {
        w.put_u64(vol_id);
        encode_volume_config(&mut w, &vol.config);
        w.put_u64(vol.next_inode);
        w.put_u64(vol.next_lease_epoch);
        w.put_u64(vol.next_snapshot_id);
        w.put_u64(vol.used_bytes);
        w.put_u64(vol.used_inodes);
        w.put_u32(vol.dirty_ops);
        w.put_bool(vol.quiescing);

        w.put_blob_id(&vol.cow_tree.committed_root);
        w.put_u64(vol.cow_tree.committed_log_index);
        w.put_len(vol.cow_tree.shard_blobs.len())?;
        for (&shard_id, blob_id) in &vol.cow_tree.shard_blobs {
            w.put_u64(shard_id);
            w.put_blob_id(blob_id);
        }

        w.put_len(vol.dirty_shards.len())?;
        for &shard in &vol.dirty_shards {
            w.put_u64(shard);
        }

        w.put_len(vol.unflushed_tail_blobs.len())?;
        for blob_id in &vol.unflushed_tail_blobs {
            w.put_blob_id(blob_id);
        }

        w.put_len(vol.snapshots.len())?;
        for snap in &vol.snapshots {
            w.put_u64(snap.snapshot_id);
            w.put_blob_id(&snap.root_blob);
            w.put_u64(snap.log_index);
            w.put_u64(snap.created_unix_ms);
        }

        w.put_len(vol.inodes.len())?;
        for (&ino, node) in &vol.inodes {
            w.put_u64(ino);
            encode_inode_attr(&mut w, &node.attr)?;
            w.put_len(node.entries.len())?;
            for (name, &child_ino) in &node.entries {
                w.put_str(name)?;
                w.put_u64(child_ino);
            }
            w.put_len(node.extents.len())?;
            for (&offset, ext) in &node.extents {
                w.put_u64(offset);
                encode_extent(&mut w, ext)?;
            }
        }

        w.put_len(vol.file_leases.len())?;
        for (&inode, holders) in &vol.file_leases {
            w.put_u64(inode);
            w.put_len(holders.len())?;
            for (&job_id, fl) in holders {
                w.put_job_id(job_id);
                w.put_u8(fl.mode as u8);
                w.put_u64(fl.epoch);
                encode_recall_state(&mut w, &fl.recall);
            }
        }

        w.put_len(vol.dir_leases.len())?;
        for (&dir_inode, dl) in &vol.dir_leases {
            w.put_u64(dir_inode);
            w.put_job_id(dl.job_id);
            w.put_u64(dl.epoch);
            w.put_u64(dl.ino_start);
            w.put_u32(dl.ino_count);
            w.put_len(dl.used_inodes.len())?;
            for &used in &dl.used_inodes {
                w.put_u64(used);
            }
            w.put_len(dl.nested_dirs.len())?;
            for &nested in &dl.nested_dirs {
                w.put_u64(nested);
            }
            w.put_u64(dl.granted_at_ms);
            encode_recall_state(&mut w, &dl.recall);
        }

        w.put_len(vol.locks.len())?;
        for (&inode, by_owner) in &vol.locks {
            w.put_u64(inode);
            w.put_len(by_owner.len())?;
            for (&(job_id, owner), intervals) in by_owner {
                w.put_job_id(job_id);
                w.put_u64(owner);
                w.put_len(intervals.len())?;
                for iv in intervals {
                    w.put_u8(iv.kind as u8);
                    w.put_u64(iv.lo);
                    w.put_u64(iv.hi);
                }
            }
        }
    }

    w.put_len(state.active_sessions.len())?;
    for (&(vol_id, job_id), sess) in &state.active_sessions {
        w.put_u64(vol_id);
        w.put_job_id(job_id);
        w.put_u64(sess.session_id);
        w.put_u64(sess.tenant_id);
        w.put_u64(sess.placement_epoch.0);
        w.put_u64(sess.client_instance);
        w.put_len(sess.applied_seqs.len())?;
        for (&seq, resp) in &sess.applied_seqs {
            w.put_u64(seq);
            encode_response(&mut w, resp)?;
        }
    }

    w.put_len(state.fenced_sessions.len())?;
    for &sid in &state.fenced_sessions {
        w.put_u64(sid);
    }

    w.put_len(state.pauses.len())?;
    for (&job_id, &pause) in &state.pauses {
        w.put_job_id(job_id);
        w.put_u64(pause.until_unix_ms);
        w.put_u64(pause.announced_epoch.0);
    }

    let mut bytes = w.into_vec();
    let crc = crc32c_update(0, &bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());
    Ok(bytes)
}

fn decode_service_snapshot(bytes: &[u8]) -> Result<(u64, LeaderTerm, ServiceState), VolumeError> {
    if bytes.len() < SNAPSHOT_MIN_BYTES {
        return Err(VolumeError::CorruptLog(format!(
            "volume snapshot too short: {} bytes (min {SNAPSHOT_MIN_BYTES})",
            bytes.len()
        )));
    }
    if bytes[0..4] != VOLUME_RAFT_SNAPSHOT_MAGIC {
        return Err(VolumeError::CorruptLog(
            "volume snapshot magic mismatch (expected RVVR)".into(),
        ));
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != VOLUME_RAFT_SNAPSHOT_VERSION {
        return Err(VolumeError::Wire(WireError::UnsupportedVersion(version)));
    }
    let body_len = bytes.len() - 4;
    let stored_crc = u32::from_le_bytes(bytes[body_len..].try_into().expect("4 crc bytes"));
    let computed_crc = crc32c_update(0, &bytes[..body_len]);
    if stored_crc != computed_crc {
        return Err(VolumeError::CorruptLog(format!(
            "volume snapshot CRC32C mismatch (stored {stored_crc:#010x}, computed {computed_crc:#010x})"
        )));
    }

    let mut r = BinReader::new(&bytes[6..body_len]);
    let applied_index = r.get_u64()?;
    let applied_term = LeaderTerm(r.get_u64()?);
    let next_session_id = r.get_u64()?;
    let leader_grace_until_ms = r.get_u64()?;
    let root_set_epoch = r.get_u64()?;

    let mut state = ServiceState::new();
    state.last_applied_index = applied_index;
    state.next_session_id = next_session_id;
    state.leader_grace_until_ms = leader_grace_until_ms;
    state.root_set_epoch = root_set_epoch;

    let vol_count = r.get_len(8)?;
    for _ in 0..vol_count {
        let vol_id = r.get_u64()?;
        let config = decode_volume_config(&mut r)?;
        let next_inode = r.get_u64()?;
        let next_lease_epoch = r.get_u64()?;
        let next_snapshot_id = r.get_u64()?;
        let used_bytes = r.get_u64()?;
        let used_inodes = r.get_u64()?;
        let dirty_ops = r.get_u32()?;
        let quiescing = r.get_bool()?;

        let committed_root = r.get_blob_id()?;
        let committed_log_index = r.get_u64()?;
        let shard_count = r.get_len(8 + BlobId::WIRE_LEN)?;
        let mut shard_blobs = BTreeMap::new();
        for _ in 0..shard_count {
            let shard_id = r.get_u64()?;
            let blob_id = r.get_blob_id()?;
            shard_blobs.insert(shard_id, blob_id);
        }
        let cow_tree = CowVolumeTree {
            shard_blobs,
            committed_root,
            committed_log_index,
        };

        let dirty_shard_count = r.get_len(8)?;
        let mut dirty_shards = BTreeSet::new();
        for _ in 0..dirty_shard_count {
            dirty_shards.insert(r.get_u64()?);
        }

        let tail_blob_count = r.get_len(BlobId::WIRE_LEN)?;
        let mut unflushed_tail_blobs = BTreeSet::new();
        for _ in 0..tail_blob_count {
            unflushed_tail_blobs.insert(r.get_blob_id()?);
        }

        let snap_count = r.get_len(24 + BlobId::WIRE_LEN)?;
        let mut snapshots = Vec::with_capacity(snap_count);
        for _ in 0..snap_count {
            snapshots.push(SnapshotRecord {
                snapshot_id: r.get_u64()?,
                root_blob: r.get_blob_id()?,
                log_index: r.get_u64()?,
                created_unix_ms: r.get_u64()?,
            });
        }

        let inode_count = r.get_len(16)?;
        let mut inodes = BTreeMap::new();
        for _ in 0..inode_count {
            let ino = r.get_u64()?;
            let attr = decode_inode_attr(&mut r)?;
            if attr.inode != ino {
                return Err(VolumeError::CorruptLog(format!(
                    "volume {vol_id} snapshot inode key {ino} != attr.inode {}",
                    attr.inode
                )));
            }
            let entry_count = r.get_len(12)?;
            let mut entries = BTreeMap::new();
            for _ in 0..entry_count {
                let name = r.get_string()?;
                let child = r.get_u64()?;
                entries.insert(name, child);
            }
            let ext_count = r.get_len(24)?;
            let mut extents = BTreeMap::new();
            for _ in 0..ext_count {
                let offset = r.get_u64()?;
                let ext = decode_extent(&mut r)?;
                if ext.file_offset != offset {
                    return Err(VolumeError::CorruptLog(format!(
                        "volume {vol_id} inode {ino} extent key {offset} != file_offset {}",
                        ext.file_offset
                    )));
                }
                extents.insert(offset, ext);
            }
            if inodes
                .insert(
                    ino,
                    TreeInode {
                        attr,
                        entries,
                        extents,
                    },
                )
                .is_some()
            {
                return Err(VolumeError::CorruptLog(format!(
                    "volume {vol_id} snapshot has duplicate inode {ino}"
                )));
            }
        }

        let file_lease_inodes = r.get_len(12)?;
        let mut file_leases = BTreeMap::new();
        for _ in 0..file_lease_inodes {
            let inode = r.get_u64()?;
            let holder_count = r.get_len(JobId::WIRE_LEN + 10)?;
            let mut holders = BTreeMap::new();
            for _ in 0..holder_count {
                let job_id = r.get_job_id()?;
                let mode = LeaseMode::from_u8(r.get_u8()?)?;
                let epoch = r.get_u64()?;
                let recall = decode_recall_state(&mut r)?;
                if let Some(ref rs) = recall {
                    state.recall_heap.push(Reverse(RecallExpiryEntry {
                        deadline_ms: rs.silence_deadline_ms,
                        volume_id: vol_id,
                        target: RecallExpiryTarget::File {
                            inode,
                            job_id,
                            epoch,
                        },
                    }));
                }
                holders.insert(
                    job_id,
                    FileLeaseState {
                        job_id,
                        mode,
                        epoch,
                        recall,
                    },
                );
            }
            file_leases.insert(inode, holders);
        }

        let dir_lease_count = r.get_len(JobId::WIRE_LEN + 32)?;
        let mut dir_leases = BTreeMap::new();
        let mut dir_lease_owner_by_inode = BTreeMap::new();
        for _ in 0..dir_lease_count {
            let dir_inode = r.get_u64()?;
            let job_id = r.get_job_id()?;
            let epoch = r.get_u64()?;
            let ino_start = r.get_u64()?;
            let ino_count = r.get_u32()?;
            let used_cnt = r.get_len(8)?;
            let mut used_inodes_set = BTreeSet::new();
            for _ in 0..used_cnt {
                used_inodes_set.insert(r.get_u64()?);
            }
            let nested_cnt = r.get_len(8)?;
            let mut nested_dirs = BTreeSet::new();
            for _ in 0..nested_cnt {
                nested_dirs.insert(r.get_u64()?);
            }
            let granted_at_ms = r.get_u64()?;
            let recall = decode_recall_state(&mut r)?;
            if let Some(ref rs) = recall {
                state.recall_heap.push(Reverse(RecallExpiryEntry {
                    deadline_ms: rs.silence_deadline_ms,
                    volume_id: vol_id,
                    target: RecallExpiryTarget::Dir { dir_inode, epoch },
                }));
            }
            if dir_lease_owner_by_inode
                .insert(dir_inode, dir_inode)
                .is_some()
            {
                return Err(VolumeError::CorruptLog(format!(
                    "volume {vol_id} snapshot has overlapping dir-lease owner for inode {dir_inode}"
                )));
            }
            for &nested in &nested_dirs {
                if dir_lease_owner_by_inode.insert(nested, dir_inode).is_some() {
                    return Err(VolumeError::CorruptLog(format!(
                        "volume {vol_id} snapshot has overlapping dir-lease owner for nested inode {nested}"
                    )));
                }
            }
            dir_leases.insert(
                dir_inode,
                DirLeaseState {
                    dir_inode,
                    job_id,
                    epoch,
                    ino_start,
                    ino_count,
                    used_inodes: used_inodes_set,
                    nested_dirs,
                    granted_at_ms,
                    recall,
                },
            );
        }

        let lock_inodes = r.get_len(12)?;
        let mut locks = BTreeMap::new();
        for _ in 0..lock_inodes {
            let inode = r.get_u64()?;
            let owner_count = r.get_len(JobId::WIRE_LEN + 12)?;
            let mut by_owner = BTreeMap::new();
            for _ in 0..owner_count {
                let job_id = r.get_job_id()?;
                let owner = r.get_u64()?;
                let iv_count = r.get_len(17)?;
                let mut intervals = Vec::with_capacity(iv_count);
                for _ in 0..iv_count {
                    intervals.push(LockedInterval {
                        kind: LockKind::from_u8(r.get_u8()?)?,
                        lo: r.get_u64()?,
                        hi: r.get_u64()?,
                    });
                }
                by_owner.insert((job_id, owner), intervals);
            }
            locks.insert(inode, by_owner);
        }

        if state
            .volumes
            .insert(
                vol_id,
                VolumeState {
                    config,
                    next_inode,
                    next_lease_epoch,
                    next_snapshot_id,
                    inodes,
                    used_bytes,
                    used_inodes,
                    cow_tree,
                    dirty_shards,
                    dirty_ops,
                    unflushed_tail_blobs,
                    snapshots,
                    file_leases,
                    dir_leases,
                    dir_lease_owner_by_inode,
                    locks,
                    quiescing,
                },
            )
            .is_some()
        {
            return Err(VolumeError::CorruptLog(format!(
                "volume snapshot has duplicate volume_id {vol_id}"
            )));
        }
    }

    let sess_count = r.get_len(JobId::WIRE_LEN + 44)?;
    for _ in 0..sess_count {
        let vol_id = r.get_u64()?;
        let job_id = r.get_job_id()?;
        let session_id = r.get_u64()?;
        let tenant_id = r.get_u64()?;
        let placement_epoch = PlacementEpoch(r.get_u64()?);
        let client_instance = r.get_u64()?;
        let seq_count = r.get_len(9)?;
        let mut applied_seqs = BTreeMap::new();
        for _ in 0..seq_count {
            let seq = r.get_u64()?;
            let resp = decode_response(&mut r)?;
            applied_seqs.insert(seq, resp);
        }
        let vol = state.volumes.get(&vol_id).ok_or_else(|| {
            VolumeError::CorruptLog(format!(
                "volume snapshot active session {session_id} references missing volume {vol_id}"
            ))
        })?;
        if vol.config.tenant_id != tenant_id {
            return Err(VolumeError::CorruptLog(format!(
                "volume snapshot active session {session_id} tenant {tenant_id} does not match volume {vol_id}"
            )));
        }
        if state
            .session_to_key
            .insert(session_id, (vol_id, job_id))
            .is_some()
        {
            return Err(VolumeError::CorruptLog(format!(
                "volume snapshot has duplicate active session_id {session_id}"
            )));
        }
        if state
            .active_sessions
            .insert(
                (vol_id, job_id),
                SessionState {
                    session_id,
                    tenant_id,
                    placement_epoch,
                    client_instance,
                    applied_seqs,
                },
            )
            .is_some()
        {
            return Err(VolumeError::CorruptLog(format!(
                "volume snapshot has duplicate active session for volume {vol_id} job {job_id:?}"
            )));
        }
    }

    let fenced_count = r.get_len(8)?;
    for _ in 0..fenced_count {
        state.fenced_sessions.insert(r.get_u64()?);
    }

    let pause_count = r.get_len(JobId::WIRE_LEN + 16)?;
    for _ in 0..pause_count {
        let job_id = r.get_job_id()?;
        let until_unix_ms = r.get_u64()?;
        let announced_epoch = PlacementEpoch(r.get_u64()?);
        state.pauses.insert(
            job_id,
            PauseState {
                until_unix_ms,
                announced_epoch,
            },
        );
    }

    r.finish()?;
    state.recall_heap_compact_at =
        MIN_RECALL_HEAP_COMPACT_THRESHOLD.max(state.recall_heap.len().saturating_mul(2));
    Ok((applied_index, applied_term, state))
}

/// Point-in-time frozen metadata clone captured on the Raft actor thread so binary encoding and
/// CRC32C checksum computation execute off the consensus loop without stalling heartbeats.
pub(crate) struct FrozenVolumeSnapshot {
    applied_index: u64,
    applied_term: LeaderTerm,
    state: ServiceState,
}

impl FrozenVolumeSnapshot {
    pub(crate) fn applied_index(&self) -> u64 {
        self.applied_index
    }

    /// Advance the recorded Raft log index up to a published `RaftNode::applied_index()` watermark
    /// known to have already been processed by the actor loop prior to snapshot capture (covering
    /// trailing `EntryKind::Noop` / `EntryKind::ConfigChange` entries that do not invoke
    /// `StateMachine::apply`).
    pub(crate) fn advance_applied_index(&mut self, index: u64) {
        if index > self.applied_index {
            self.applied_index = index;
        }
        if index > self.state.last_applied_index {
            self.state.last_applied_index = index;
        }
    }

    /// Pre-validate every collection length and string cap checked by [`encode_service_snapshot`]
    /// so `begin_async_snapshot` can fall back cleanly to synchronous `encode_snapshot` instead
    /// of panicking on the background Raft compaction thread.
    pub(crate) fn validate_wire_limits(&self) -> Result<(), VolumeError> {
        let s = &self.state;
        validate_wire_len(s.volumes.len())?;
        for vol in s.volumes.values() {
            validate_wire_len(vol.cow_tree.shard_blobs.len())?;
            validate_wire_len(vol.dirty_shards.len())?;
            validate_wire_len(vol.unflushed_tail_blobs.len())?;
            validate_wire_len(vol.snapshots.len())?;
            validate_wire_len(vol.inodes.len())?;
            for node in vol.inodes.values() {
                node.attr.checked_target()?;
                validate_wire_len(node.entries.len())?;
                for name in node.entries.keys() {
                    validate_wire_str(name)?;
                }
                validate_wire_len(node.extents.len())?;
                for ext in node.extents.values() {
                    validate_extent_wire_limits(ext)?;
                }
            }
            validate_wire_len(vol.file_leases.len())?;
            for holders in vol.file_leases.values() {
                validate_wire_len(holders.len())?;
            }
            validate_wire_len(vol.dir_leases.len())?;
            for dl in vol.dir_leases.values() {
                validate_wire_len(dl.used_inodes.len())?;
                validate_wire_len(dl.nested_dirs.len())?;
            }
            validate_wire_len(vol.locks.len())?;
            for by_owner in vol.locks.values() {
                validate_wire_len(by_owner.len())?;
                for intervals in by_owner.values() {
                    validate_wire_len(intervals.len())?;
                }
            }
        }
        validate_wire_len(s.active_sessions.len())?;
        for sess in s.active_sessions.values() {
            validate_wire_len(sess.applied_seqs.len())?;
            for resp in sess.applied_seqs.values() {
                validate_response_wire_limits(resp)?;
            }
        }
        validate_wire_len(s.fenced_sessions.len())?;
        validate_wire_len(s.pauses.len())?;
        Ok(())
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>, VolumeError> {
        encode_service_snapshot(&self.state, self.applied_index, self.applied_term)
    }
}

/// Outcome of applying one committed Raft log record to [`VolumeStateMachineCore`].
pub(crate) enum ApplyError {
    /// Record could not be decoded (unsupported `LOG_CMD_VERSION`, truncated, unknown tag).
    /// Fatal: `last_applied_index` is NOT advanced and the node must halt serving.
    FatalDecode { message: String },
    /// Record decoded cleanly and deterministic command execution returned an error.
    /// `last_applied_index` advances normally.
    Command(VolumeError),
}

fn format_log_cmd_decode_error(
    context: &str,
    index: u64,
    payload: &[u8],
    err: &VolumeError,
) -> String {
    if let VolumeError::Wire(WireError::UnsupportedVersion(found)) = err {
        format!(
            "{context} at index {index} has unsupported command version {found} (expected {LOG_CMD_VERSION})"
        )
    } else if payload.len() >= 2 {
        let found = u16::from_le_bytes([payload[0], payload[1]]);
        format!("{context} at index {index} (command version {found}) failed to decode: {err}")
    } else {
        format!(
            "{context} at index {index} (truncated, {} bytes) failed to decode: {err}",
            payload.len()
        )
    }
}

pub(crate) fn validate_log_command_payload(index: u64, payload: &[u8]) -> Result<(), VolumeError> {
    LogCommand::decode(payload).map(|_| ()).map_err(|err| {
        VolumeError::CorruptLog(format_log_cmd_decode_error(
            "recovered Raft log record",
            index,
            payload,
            &err,
        ))
    })
}

pub(crate) fn validate_snapshot_bytes(bytes: &[u8]) -> Result<(), VolumeError> {
    decode_service_snapshot(bytes).map(|_| ())
}

/// Internal deterministic volume state-machine core driven by [`crate::VolumeRaftStateMachine`].
pub(crate) struct VolumeStateMachineCore {
    noop_store: MemoryStore,
    state: ServiceState,
    last_applied_index: u64,
    last_applied_term: LeaderTerm,
}

impl VolumeStateMachineCore {
    pub(crate) fn new() -> Self {
        Self {
            noop_store: MemoryStore::new(),
            state: ServiceState::new(),
            last_applied_index: 0,
            last_applied_term: LeaderTerm(0),
        }
    }

    pub(crate) fn last_applied_index(&self) -> u64 {
        self.last_applied_index
    }

    pub(crate) fn last_applied_term(&self) -> LeaderTerm {
        self.last_applied_term
    }

    pub(crate) fn volume_count(&self) -> usize {
        self.state.volumes.len()
    }

    pub(crate) fn session_client_instance(
        &self,
        volume_id: VolumeId,
        job_id: JobId,
    ) -> Option<u64> {
        self.state
            .active_sessions
            .get(&(volume_id, job_id))
            .map(|s| s.client_instance)
    }

    pub(crate) fn session_applied_seq_count(
        &self,
        volume_id: VolumeId,
        job_id: JobId,
    ) -> Option<usize> {
        self.state
            .active_sessions
            .get(&(volume_id, job_id))
            .map(|s| s.applied_seqs.len())
    }

    pub(crate) fn pause_entry(&self, job_id: JobId) -> Option<(u64, PlacementEpoch)> {
        self.state
            .pauses
            .get(&job_id)
            .map(|p| (p.until_unix_ms, p.announced_epoch))
    }

    pub(crate) fn pause_count(&self) -> usize {
        self.state.pauses.len()
    }

    pub(crate) fn file_recall_silence_deadline(
        &self,
        volume_id: VolumeId,
        inode: InodeId,
        job_id: JobId,
    ) -> Option<u64> {
        self.state
            .volumes
            .get(&volume_id)
            .and_then(|v| v.file_leases.get(&inode))
            .and_then(|holders| holders.get(&job_id))
            .and_then(|l| l.recall.as_ref())
            .map(|r| r.silence_deadline_ms)
    }

    pub(crate) fn apply_committed(
        &mut self,
        index: u64,
        term: LeaderTerm,
        payload: &[u8],
    ) -> Result<(), ApplyError> {
        if index <= self.last_applied_index {
            return Ok(());
        }
        let cmd = LogCommand::decode(payload).map_err(|err| ApplyError::FatalDecode {
            message: format_log_cmd_decode_error("committed Raft log record", index, payload, &err),
        })?;
        let res = apply_log_command(&mut self.state, &self.noop_store, index, cmd, true);
        self.last_applied_index = index;
        self.state.last_applied_index = index;
        if term > self.last_applied_term {
            self.last_applied_term = term;
        }
        match res {
            Ok(_) => Ok(()),
            Err(err) => Err(ApplyError::Command(err)),
        }
    }

    pub(crate) fn on_leader_noop(&mut self, term: LeaderTerm) {
        if term > self.last_applied_term {
            self.last_applied_term = term;
        }
    }

    pub(crate) fn capture_frozen_snapshot(&self) -> FrozenVolumeSnapshot {
        FrozenVolumeSnapshot {
            applied_index: self.last_applied_index,
            applied_term: self.last_applied_term,
            state: self.state.clone(),
        }
    }

    pub(crate) fn encode_snapshot(&self) -> Result<Vec<u8>, VolumeError> {
        encode_service_snapshot(&self.state, self.last_applied_index, self.last_applied_term)
    }

    pub(crate) fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), VolumeError> {
        let (applied_index, applied_term, restored) = decode_service_snapshot(bytes)?;
        self.state = restored;
        self.last_applied_index = applied_index;
        self.last_applied_term = applied_term;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use rvisor_blob::MemoryStore;

    use super::*;
    use crate::clock::ManualClock;
    use crate::log::{LocalWalVolumeLog, LogEntry};

    #[test]
    fn import_preflight_matches_ordered_application() {
        let mut vol = VolumeState::new(VolumeConfig::default(), 1, CowVolumeTree::default());
        vol.create_directory_or_symlink(ROOT_INODE, "link", 0o777, 0, 0, 1, None, Some(b"x"))
            .unwrap();
        let file = |path: &str, size| ResolvedImportFile {
            rel_path: path.split('/').map(str::to_owned).collect(),
            size,
            mtime_unix_ms: 1,
            extents: vec![],
        };
        apply_import(&mut vol, ROOT_INODE, 1, &[file("d/file", 3)]).unwrap();
        let compare = |vol: &VolumeState, keys: &[(&str, u64)]| {
            let files: Vec<_> = keys.iter().map(|&(key, size)| file(key, size)).collect();
            let expected = apply_import(&mut vol.clone(), ROOT_INODE, 1, &files)
                .map(|_| ())
                .map_err(|e| e.to_string());
            let actual = validate_import(
                vol,
                ROOT_INODE,
                files.iter().map(|f| (f.rel_path.as_slice(), f.size)),
            )
            .map_err(|e| e.to_string());
            assert_eq!(actual, expected, "{keys:?}");
            actual
        };
        for (keys, max_inodes, max_bytes) in [
            (vec![("a", 0), ("a/b", 0)], 0, 0),
            (vec![("a/b", 0), ("a", 0)], 0, 0),
            (vec![("a/b", 0), ("a/c", 1)], 7, 5),
            (vec![("link", 2)], 0, 0),
            (vec![("link/child", 0)], 0, 0),
            (vec![("a/b", 0)], 5, 0),
            (vec![("d/file", 4)], 0, 4),
            (vec![("d/file", 0), ("d/file", 3)], 4, 4),
            (vec![("d/file", 0), ("new", 3)], 5, 4),
            (vec![("a", u64::MAX - 4), ("a", 5)], 0, 0),
            (vec![("a", u64::MAX)], 0, 0),
        ] {
            vol.config.max_inodes = max_inodes;
            vol.config.max_bytes = max_bytes;
            let _ = compare(&vol, &keys);
        }
        let mut empty = VolumeState::new(
            VolumeConfig {
                max_inodes: 4,
                ..Default::default()
            },
            1,
            CowVolumeTree::default(),
        );
        let keys = [("a/x", 0), ("a/y", 0), ("a/y", 0), ("a/y", 0)];
        for (next_inode, succeeds) in [(u64::MAX - 3, true), (u64::MAX, false)] {
            empty.next_inode = next_inode;
            assert_eq!(compare(&empty, &keys).is_ok(), succeeds);
        }

        let mut aliased = VolumeState::new(
            VolumeConfig {
                max_bytes: 1,
                ..Default::default()
            },
            1,
            CowVolumeTree::default(),
        );
        apply_import(&mut aliased, ROOT_INODE, 1, &[file("a", 1), file("c", 0)]).unwrap();
        let root = aliased.inodes.get_mut(&ROOT_INODE).unwrap();
        root.entries.insert("b".into(), root.entries["a"]);
        assert!(compare(&aliased, &[("a", 0), ("c", 1), ("b", 1)]).is_err());
        apply_import(&mut aliased, ROOT_INODE, 1, &[file("a", 0)]).unwrap();
        assert!(compare(&aliased, &[("a", 1), ("b", 1)]).is_ok());

        let mut dangling = VolumeState::new(VolumeConfig::default(), 1, CowVolumeTree::default());
        let root = dangling.inodes.get_mut(&ROOT_INODE).unwrap();
        root.entries.insert("b".into(), u64::MAX);
        let missing = VolumeError::NotFound(format!("inode {}", u64::MAX)).to_string();
        for key in ["b", "b/child"] {
            assert_eq!(compare(&dangling, &[(key, 0)]), Err(missing.clone()));
        }
    }

    struct ToggleLeaderLog {
        snapshot: std::sync::OnceLock<(u64, Vec<u8>)>,
        is_leader: AtomicBool,
        inner: LocalWalVolumeLog,
    }

    impl ToggleLeaderLog {
        fn new() -> Self {
            Self {
                snapshot: Default::default(),
                is_leader: AtomicBool::new(true),
                inner: LocalWalVolumeLog::in_memory(),
            }
        }
    }

    impl VolumeLog for ToggleLeaderLog {
        fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, VolumeError> {
            Ok(self.snapshot.get().cloned())
        }

        fn append(&self, payload: &[u8]) -> Result<u64, VolumeError> {
            if !self.is_leader.load(Ordering::SeqCst) {
                return Err(VolumeError::NotLeader {
                    leader_hint: None,
                    term: self.inner.leader_term(),
                });
            }
            self.inner.append(payload)
        }

        fn replay_from(&self, from_index: u64) -> Result<Vec<LogEntry>, VolumeError> {
            self.inner.replay_from(from_index)
        }

        fn leader_term(&self) -> LeaderTerm {
            self.inner.leader_term()
        }

        fn compact_up_to(&self, up_to_index: u64) -> Result<(), VolumeError> {
            self.inner.compact_up_to(up_to_index)
        }

        fn last_index(&self) -> u64 {
            self.inner.last_index()
        }
    }

    #[test]
    fn exhausted_import_preserves_wal_for_reopen() {
        let log = Arc::new(ToggleLeaderLog::new());
        let store = Arc::new(MemoryStore::new());
        let open = || {
            VolumeService::open(
                store.clone(),
                log.clone(),
                Arc::new(ManualClock::new(1)),
                None,
                Default::default(),
            )
            .unwrap()
        };
        let svc = open();
        svc.create_volume(
            1,
            VolumeConfig {
                max_inodes: 4,
                ..Default::default()
            },
        )
        .unwrap();
        {
            let mut state = svc.state.lock().unwrap();
            state.volumes.get_mut(&1).unwrap().next_inode = u64::MAX - 1;
            let index = state.last_applied_index;
            log.snapshot
                .set((
                    index,
                    encode_service_snapshot(&state, index, log.leader_term()).unwrap(),
                ))
                .unwrap();
        }
        drop(svc);
        let svc = open();
        let (session_id, _, _) = svc
            .open_session(1, 0, JobId::new(1, 1), PlacementEpoch(1), vec![])
            .unwrap();
        let call = |seq, request| {
            svc.execute(VolumeRequestEnvelope {
                session_id,
                seq,
                request,
            })
        };
        let VolumeResponse::DirLeaseGranted {
            epoch, ino_start, ..
        } = call(
            1,
            VolumeRequest::AcquireDirLease {
                dir_inode: ROOT_INODE,
                reserved_ino_count: 1,
            },
        )
        .unwrap()
        else {
            panic!("expected reservation")
        };
        assert_eq!(ino_start, u64::MAX - 1);
        call(
            2,
            VolumeRequest::ReleaseDirLease {
                dir_inode: ROOT_INODE,
                epoch,
            },
        )
        .unwrap();
        let before = log.last_index();
        let result = svc.execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::ImportBucketPrefix {
                volume_id: 1,
                grant_id: 1,
                bucket: "b".into(),
                prefix: String::new(),
                target_dir: ROOT_INODE,
                eager: false,
                objects: ["a/x", "a/y", "a/y", "a/y"]
                    .into_iter()
                    .map(|key| ImportedBucketObject {
                        key: key.into(),
                        size: 0,
                        pin: crate::proto::ExternalPin::ETag("empty".into()),
                        mtime_unix_ms: 1,
                    })
                    .collect(),
            },
        });
        assert_eq!(log.last_index(), before);
        assert!(
            matches!(result, Err(VolumeError::InvalidArgument(ref msg)) if msg == "inode space exhausted")
        );
        drop(svc);
        let reopened = open();
        assert_eq!(reopened.last_applied_index(), before);
        let state = reopened.state.lock().unwrap();
        assert_eq!(state.volumes[&1].next_inode, u64::MAX);
        assert!(state.volumes[&1].inodes[&ROOT_INODE].entries.is_empty());
    }

    #[test]
    fn creates_at_the_end_of_the_inode_space_are_refused_before_appending() {
        let log = Arc::new(ToggleLeaderLog::new());
        let svc = VolumeService::open(
            Arc::new(MemoryStore::new()),
            log.clone(),
            Arc::new(ManualClock::new(1)),
            None,
            Default::default(),
        )
        .unwrap();
        svc.create_volume(1, VolumeConfig::default()).unwrap();
        let (session_id, _, _) = svc
            .open_session(1, 0, JobId::new(1, 1), PlacementEpoch(1), vec![])
            .unwrap();
        let seq = std::cell::Cell::new(0);
        let call = |request| {
            seq.set(seq.get() + 1);
            svc.execute(VolumeRequestEnvelope {
                session_id,
                seq: seq.get(),
                request,
            })
        };
        let create = |name: &str| VolumeRequest::Create {
            parent: ROOT_INODE,
            name: name.into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        };
        svc.state
            .lock()
            .unwrap()
            .volumes
            .get_mut(&1)
            .unwrap()
            .next_inode = u64::MAX - 1;
        let VolumeResponse::Attr { attr } = call(create("last")).unwrap() else {
            panic!("expected attr")
        };
        assert_eq!(attr.inode, u64::MAX - 1);

        let before = log.last_index();
        let used = svc.state.lock().unwrap().volumes[&1].used_inodes;
        for request in [
            create("file"),
            VolumeRequest::Mkdir {
                parent: ROOT_INODE,
                name: "dir".into(),
                mode: 0o755,
                uid: 0,
                gid: 0,
            },
            VolumeRequest::Symlink {
                parent: ROOT_INODE,
                name: "link".into(),
                target: b"last".to_vec(),
                mode: 0o777,
                uid: 0,
                gid: 0,
            },
        ] {
            let result = call(request);
            assert!(
                matches!(result, Err(VolumeError::InvalidArgument(ref msg)) if msg == "inode space exhausted"),
                "{result:?}"
            );
        }
        assert_eq!(log.last_index(), before);
        let state = svc.state.lock().unwrap();
        let vol = &state.volumes[&1];
        assert_eq!(vol.next_inode, u64::MAX);
        assert_eq!(vol.used_inodes, used);
        let entries = &vol.inodes[&ROOT_INODE].entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries["last"], u64::MAX - 1);
    }

    #[test]
    fn a_dir_lease_reserves_at_most_the_configured_inode_count() {
        let log = Arc::new(ToggleLeaderLog::new());
        let svc = VolumeService::open(
            Arc::new(MemoryStore::new()),
            log.clone(),
            Arc::new(ManualClock::new(1)),
            None,
            Default::default(),
        )
        .unwrap();
        svc.create_volume(1, VolumeConfig::default()).unwrap();
        let (session_id, _, _) = svc
            .open_session(1, 0, JobId::new(1, 1), PlacementEpoch(1), vec![])
            .unwrap();
        let cap = svc.config().max_dir_lease_inodes;
        let acquire = |seq, reserved_ino_count| {
            svc.execute(VolumeRequestEnvelope {
                session_id,
                seq,
                request: VolumeRequest::AcquireDirLease {
                    dir_inode: ROOT_INODE,
                    reserved_ino_count,
                },
            })
        };
        let before = log.last_index();
        let next = svc.state.lock().unwrap().volumes[&1].next_inode;

        let result = acquire(1, cap + 1);
        assert!(
            matches!(result, Err(VolumeError::InvalidArgument(_))),
            "{result:?}"
        );
        assert_eq!(log.last_index(), before);
        assert_eq!(svc.state.lock().unwrap().volumes[&1].next_inode, next);

        let VolumeResponse::DirLeaseGranted {
            ino_start,
            ino_count,
            ..
        } = acquire(2, cap).unwrap()
        else {
            panic!("expected reservation")
        };
        assert_eq!((ino_start, ino_count), (next, cap));
        assert_eq!(
            svc.state.lock().unwrap().volumes[&1].next_inode,
            next + u64::from(cap)
        );
    }

    #[test]
    fn a_committed_grant_replays_the_same_under_a_smaller_cap() {
        let log = Arc::new(ToggleLeaderLog::new());
        let store = Arc::new(MemoryStore::new());
        let open = |max_dir_lease_inodes| {
            VolumeService::open(
                store.clone(),
                log.clone(),
                Arc::new(ManualClock::new(1)),
                None,
                VolumeServiceConfig {
                    max_dir_lease_inodes,
                    ..Default::default()
                },
            )
            .unwrap()
        };
        let svc = open(70_000);
        svc.create_volume(1, VolumeConfig::default()).unwrap();
        let (session_id, _, _) = svc
            .open_session(1, 0, JobId::new(1, 1), PlacementEpoch(1), vec![])
            .unwrap();
        let call = |seq, request| {
            svc.execute(VolumeRequestEnvelope {
                session_id,
                seq,
                request,
            })
            .unwrap()
        };
        call(
            1,
            VolumeRequest::AcquireDirLease {
                dir_inode: ROOT_INODE,
                reserved_ino_count: 70_000,
            },
        );
        let VolumeResponse::Attr { attr } = call(
            2,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "file".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        ) else {
            panic!("expected attr")
        };
        assert_eq!(attr.inode, ROOT_INODE + 1 + 70_000);
        let next = svc.state.lock().unwrap().volumes[&1].next_inode;
        drop(svc);

        let reopened = open(1);
        let state = reopened.state.lock().unwrap();
        let vol = &state.volumes[&1];
        assert_eq!(vol.next_inode, next);
        assert_eq!(vol.inodes[&ROOT_INODE].entries["file"], attr.inode);
    }

    #[test]
    fn import_through_an_entry_whose_inode_is_missing_is_refused_before_appending() {
        let log = Arc::new(LocalWalVolumeLog::in_memory());
        let svc = VolumeService::open(
            Arc::new(MemoryStore::new()),
            log.clone(),
            Arc::new(ManualClock::new(1)),
            None,
            Default::default(),
        )
        .unwrap();
        svc.create_volume(1, VolumeConfig::default()).unwrap();
        {
            let mut state = svc.state.lock().unwrap();
            let vol = state.volumes.get_mut(&1).unwrap();
            let root = vol.inodes.get_mut(&ROOT_INODE).unwrap();
            root.entries.insert("b".into(), u64::MAX);
        }
        let before = log.last_index();
        for key in ["b/child", "b"] {
            let result = svc.execute(VolumeRequestEnvelope {
                session_id: 0,
                seq: 0,
                request: VolumeRequest::ImportBucketPrefix {
                    volume_id: 1,
                    grant_id: 1,
                    bucket: "b".into(),
                    prefix: String::new(),
                    target_dir: ROOT_INODE,
                    eager: false,
                    objects: vec![ImportedBucketObject {
                        key: key.into(),
                        size: 0,
                        pin: crate::proto::ExternalPin::ETag("empty".into()),
                        mtime_unix_ms: 1,
                    }],
                },
            });
            assert!(
                matches!(result, Err(VolumeError::NotFound(ref msg)) if *msg == format!("inode {}", u64::MAX)),
                "{key}"
            );
            assert_eq!(log.last_index(), before);
        }
    }

    #[test]
    fn recall_heap_recovers_pending_file_and_dir_recalls_across_wal_replay() {
        let store = Arc::new(MemoryStore::new());
        let log = Arc::new(LocalWalVolumeLog::in_memory());
        let clock = Arc::new(ManualClock::new(1_000));
        let cfg = VolumeServiceConfig {
            recall_silence_ms: 5_000,
            leader_grace_ms: 10_000,
            ..VolumeServiceConfig::default()
        };

        let svc1 =
            VolumeService::open(store.clone(), log.clone(), clock.clone(), None, cfg.clone())
                .unwrap();
        svc1.create_volume(1, VolumeConfig::default()).unwrap();
        let (sa, _, _) = svc1
            .open_session(1, 0, JobId::new(1, 1), PlacementEpoch(1), vec![])
            .unwrap();
        let (sb, _, _) = svc1
            .open_session(1, 0, JobId::new(1, 2), PlacementEpoch(1), vec![])
            .unwrap();

        // Create file + directory, acquire leases under job 1.
        let VolumeResponse::Attr { attr: f_attr } = svc1
            .execute(VolumeRequestEnvelope {
                session_id: sa,
                seq: 1,
                request: VolumeRequest::Create {
                    parent: ROOT_INODE,
                    name: "f".into(),
                    mode: 0o644,
                    uid: 0,
                    gid: 0,
                    exclusive: true,
                },
            })
            .unwrap()
        else {
            unreachable!();
        };
        let VolumeResponse::Attr { attr: d_attr } = svc1
            .execute(VolumeRequestEnvelope {
                session_id: sa,
                seq: 2,
                request: VolumeRequest::Mkdir {
                    parent: ROOT_INODE,
                    name: "d".into(),
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                },
            })
            .unwrap()
        else {
            unreachable!();
        };
        let VolumeResponse::LeaseGranted { epoch: f_ep, .. } = svc1
            .execute(VolumeRequestEnvelope {
                session_id: sa,
                seq: 3,
                request: VolumeRequest::AcquireLease {
                    inode: f_attr.inode,
                    mode: LeaseMode::Exclusive,
                },
            })
            .unwrap()
        else {
            unreachable!();
        };
        let VolumeResponse::DirLeaseGranted { epoch: d_ep, .. } = svc1
            .execute(VolumeRequestEnvelope {
                session_id: sa,
                seq: 4,
                request: VolumeRequest::AcquireDirLease {
                    dir_inode: d_attr.inode,
                    reserved_ino_count: 8,
                },
            })
            .unwrap()
        else {
            unreachable!();
        };

        // Trigger both file recall and dir recall at T=1_000 (initial deadline 6_000).
        assert!(matches!(
            svc1.execute(VolumeRequestEnvelope {
                session_id: sb,
                seq: 1,
                request: VolumeRequest::AcquireLease {
                    inode: f_attr.inode,
                    mode: LeaseMode::Exclusive,
                },
            })
            .unwrap(),
            VolumeResponse::LeasePendingRecall { .. }
        ));
        assert!(matches!(
            svc1.execute(VolumeRequestEnvelope {
                session_id: sb,
                seq: 2,
                request: VolumeRequest::AcquireDirLease {
                    dir_inode: d_attr.inode,
                    reserved_ino_count: 4,
                },
            })
            .unwrap(),
            VolumeResponse::DirLeasePendingRecall { .. }
        ));

        // Extend dir recall via progress at T=4_000 -> deadline 9_000.
        clock.set_ms(4_000);
        svc1.execute(VolumeRequestEnvelope {
            session_id: sa,
            seq: 5,
            request: VolumeRequest::ReportRecallProgress {
                inode: d_attr.inode,
                epoch: d_ep,
                bytes_remaining: 512,
            },
        })
        .unwrap();
        let _ = f_ep;

        // Reopen service from WAL (simulating restart / failover replay).
        drop(svc1);
        let svc2 = VolumeService::open(store, log, clock.clone(), None, cfg).unwrap();

        clock.set_ms(5_999);
        assert_eq!(svc2.tick_timeouts().unwrap(), 0);
        // At T=6_000, file recall expires while progress-extended dir recall survives until 9_000.
        clock.set_ms(6_000);
        assert_eq!(svc2.tick_timeouts().unwrap(), 1);
        clock.set_ms(8_999);
        assert_eq!(svc2.tick_timeouts().unwrap(), 0);
        clock.set_ms(9_000);
        assert_eq!(svc2.tick_timeouts().unwrap(), 1);
    }

    #[test]
    fn recall_heap_preserves_entries_on_not_leader_error_and_compacts_under_churn() {
        let store = Arc::new(MemoryStore::new());
        let log = Arc::new(ToggleLeaderLog::new());
        let clock = Arc::new(ManualClock::new(1_000));
        let svc = VolumeService::open(
            store,
            log.clone(),
            clock.clone(),
            None,
            VolumeServiceConfig {
                recall_silence_ms: 5_000,
                ..VolumeServiceConfig::default()
            },
        )
        .unwrap();
        svc.create_volume(1, VolumeConfig::default()).unwrap();
        let (sa, _, _) = svc
            .open_session(1, 0, JobId::new(1, 1), PlacementEpoch(1), vec![])
            .unwrap();
        let (sb, _, _) = svc
            .open_session(1, 0, JobId::new(1, 2), PlacementEpoch(1), vec![])
            .unwrap();
        let VolumeResponse::Attr { attr } = svc
            .execute(VolumeRequestEnvelope {
                session_id: sa,
                seq: 1,
                request: VolumeRequest::Create {
                    parent: ROOT_INODE,
                    name: "hot".into(),
                    mode: 0o644,
                    uid: 0,
                    gid: 0,
                    exclusive: true,
                },
            })
            .unwrap()
        else {
            unreachable!();
        };

        // Part 1: NotLeader during tick_timeouts() must NOT lose the expired recall entry.
        svc.execute(VolumeRequestEnvelope {
            session_id: sa,
            seq: 2,
            request: VolumeRequest::AcquireLease {
                inode: attr.inode,
                mode: LeaseMode::Exclusive,
            },
        })
        .unwrap();
        assert!(matches!(
            svc.execute(VolumeRequestEnvelope {
                session_id: sb,
                seq: 1,
                request: VolumeRequest::AcquireLease {
                    inode: attr.inode,
                    mode: LeaseMode::Exclusive,
                },
            })
            .unwrap(),
            VolumeResponse::LeasePendingRecall { .. }
        ));
        clock.set_ms(6_000);
        log.is_leader.store(false, Ordering::SeqCst);
        assert!(matches!(
            svc.tick_timeouts(),
            Err(VolumeError::NotLeader { .. })
        ));
        log.is_leader.store(true, Ordering::SeqCst);
        assert_eq!(svc.tick_timeouts().unwrap(), 1);

        // Part 2: Graceful release before deadline across > 4096 recalls compacts the heap cleanly.
        let mut seq_a = 10u64;
        for seq_b in (10u64..).take(MIN_RECALL_HEAP_COMPACT_THRESHOLD + 200) {
            let VolumeResponse::LeaseGranted { epoch, .. } = svc
                .execute(VolumeRequestEnvelope {
                    session_id: sa,
                    seq: seq_a,
                    request: VolumeRequest::AcquireLease {
                        inode: attr.inode,
                        mode: LeaseMode::Exclusive,
                    },
                })
                .unwrap()
            else {
                unreachable!();
            };
            seq_a += 1;
            let _ = svc
                .execute(VolumeRequestEnvelope {
                    session_id: sb,
                    seq: seq_b,
                    request: VolumeRequest::AcquireLease {
                        inode: attr.inode,
                        mode: LeaseMode::Exclusive,
                    },
                })
                .unwrap();
            svc.execute(VolumeRequestEnvelope {
                session_id: sa,
                seq: seq_a,
                request: VolumeRequest::ReleaseLease {
                    inode: attr.inode,
                    epoch,
                },
            })
            .unwrap();
            seq_a += 1;
        }
        let guard = svc.state.lock().unwrap();
        assert!(
            guard.recall_heap.len() < MIN_RECALL_HEAP_COMPACT_THRESHOLD,
            "expected recall_heap compaction to prune released entries, got {}",
            guard.recall_heap.len()
        );
    }

    #[test]
    fn rename_noop_same_inode_destination_returns_attr() {
        let mut vol = VolumeState::new(VolumeConfig::default(), 1_000, CowVolumeTree::default());
        let job = JobId::new(1, 1);

        let created = match apply_volume_mutation(
            &mut vol,
            job,
            1_000,
            0,
            &VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "orig".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr,
            other => panic!("expected Attr, got {other:?}"),
        };

        // Inject a second directory entry pointing to the same inode to exercise the
        // `dst_existing == Some(src_ino)` no-op path directly.
        vol.inodes
            .get_mut(&ROOT_INODE)
            .unwrap()
            .entries
            .insert("alias".into(), created.inode);

        let resp = apply_volume_mutation(
            &mut vol,
            job,
            2_000,
            0,
            &VolumeRequest::Rename {
                old_parent: ROOT_INODE,
                old_name: "orig".into(),
                new_parent: ROOT_INODE,
                new_name: "alias".into(),
            },
        )
        .unwrap();
        match resp {
            VolumeResponse::Renamed {
                attr,
                replaced_inode,
            } => {
                assert_eq!(attr, created);
                assert_eq!(replaced_inode, None);
            }
            other => panic!("expected Renamed on same-inode no-op rename, got {other:?}"),
        }
    }

    #[test]
    fn rename_nested_dir_out_of_leased_root_detaches_from_old_lease() {
        let store = Arc::new(MemoryStore::new());
        let log = Arc::new(ToggleLeaderLog::new());
        let clock = Arc::new(ManualClock::new(1_000));
        let svc = VolumeService::open(
            store,
            log.clone(),
            clock,
            None,
            VolumeServiceConfig::default(),
        )
        .unwrap();
        svc.create_volume(1, VolumeConfig::default()).unwrap();
        let job_a = JobId::new(1, 1);
        let job_b = JobId::new(1, 2);
        let (sa, _, _) = svc
            .open_session(1, 0, job_a, PlacementEpoch(1), vec![])
            .unwrap();
        let (sb, _, _) = svc
            .open_session(1, 0, job_b, PlacementEpoch(1), vec![])
            .unwrap();

        let exec = |session_id, seq, request| {
            svc.execute(VolumeRequestEnvelope {
                session_id,
                seq,
                request,
            })
        };

        let old_root = match exec(
            sa,
            1,
            VolumeRequest::Mkdir {
                parent: ROOT_INODE,
                name: "old_root".into(),
                mode: 0o755,
                uid: 0,
                gid: 0,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("expected Attr, got {other:?}"),
        };
        let outside = match exec(
            sa,
            2,
            VolumeRequest::Mkdir {
                parent: ROOT_INODE,
                name: "outside".into(),
                mode: 0o755,
                uid: 0,
                gid: 0,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("expected Attr, got {other:?}"),
        };

        let (old_ep, ino_start) = match exec(
            sa,
            3,
            VolumeRequest::AcquireDirLease {
                dir_inode: old_root,
                reserved_ino_count: 8,
            },
        )
        .unwrap()
        {
            VolumeResponse::DirLeaseGranted {
                epoch, ino_start, ..
            } => (epoch, ino_start),
            other => panic!("expected DirLeaseGranted, got {other:?}"),
        };
        let nested = ino_start;
        let grandchild = ino_start + 1;
        exec(
            sa,
            4,
            VolumeRequest::PublishDirBatch {
                dir_inode: old_root,
                epoch: old_ep,
                ops: vec![
                    DirBatchOp::Mkdir {
                        parent: old_root,
                        inode: nested,
                        name: "nested".into(),
                        mode: 0o755,
                        uid: 0,
                        gid: 0,
                        mtime_unix_ms: 1_001,
                    },
                    DirBatchOp::Mkdir {
                        parent: nested,
                        inode: grandchild,
                        name: "grandchild".into(),
                        mode: 0o755,
                        uid: 0,
                        gid: 0,
                        mtime_unix_ms: 1_002,
                    },
                ],
            },
        )
        .unwrap();

        {
            let guard = svc.state.lock().unwrap();
            let vol = &guard.volumes[&1];
            assert!(vol.dir_leases[&old_root].nested_dirs.contains(&nested));
            assert!(vol.dir_leases[&old_root].nested_dirs.contains(&grandchild));
            assert_eq!(vol.dir_lease_owner_by_inode.get(&nested), Some(&old_root));
            assert_eq!(
                vol.dir_lease_owner_by_inode.get(&grandchild),
                Some(&old_root)
            );
        }

        // Move `nested` (containing `grandchild`) out of `old_root` into `outside`.
        exec(
            sa,
            5,
            VolumeRequest::Rename {
                old_parent: old_root,
                old_name: "nested".into(),
                new_parent: outside,
                new_name: "moved".into(),
            },
        )
        .unwrap();

        {
            let guard = svc.state.lock().unwrap();
            let vol = &guard.volumes[&1];
            assert!(!vol.dir_leases[&old_root].nested_dirs.contains(&nested));
            assert!(!vol.dir_leases[&old_root].nested_dirs.contains(&grandchild));
            assert_eq!(vol.dir_lease_owner_by_inode.get(&nested), None);
            assert_eq!(vol.dir_lease_owner_by_inode.get(&grandchild), None);
        }

        // Operations by Job B on the moved subtree must NOT cause a spurious recall on `old_root`.
        assert!(exec(sb, 1, VolumeRequest::Readdir { dir: nested }).is_ok());
        assert!(exec(sb, 2, VolumeRequest::Readdir { dir: grandchild }).is_ok());
        assert!(svc.poll_recalls(1, job_a).is_empty());

        // Acquiring a fresh lease on `nested` and then releasing `old_root` preserves `nested`'s lease.
        exec(
            sa,
            6,
            VolumeRequest::AcquireDirLease {
                dir_inode: nested,
                reserved_ino_count: 4,
            },
        )
        .unwrap();
        exec(
            sa,
            7,
            VolumeRequest::ReleaseDirLease {
                dir_inode: old_root,
                epoch: old_ep,
            },
        )
        .unwrap();

        assert!(matches!(
            exec(sb, 3, VolumeRequest::Readdir { dir: nested }),
            Err(VolumeError::DirLeasePendingRecall { dir_inode, holder_job_id })
                if dir_inode == nested && holder_job_id == job_a
        ));

        // Snapshot encode/decode round-trip must succeed cleanly.
        let snap = {
            let guard = svc.state.lock().unwrap();
            encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term()).unwrap()
        };
        let (_idx, _term, restored) = decode_service_snapshot(&snap).unwrap();
        assert!(restored.volumes[&1].dir_leases.contains_key(&nested));
        assert!(!restored.volumes[&1].dir_leases.contains_key(&old_root));
    }

    #[test]
    fn rename_replacing_empty_nested_dir_and_unlink_clean_dir_lease_bookkeeping() {
        let store = Arc::new(MemoryStore::new());
        let log = Arc::new(ToggleLeaderLog::new());
        let clock = Arc::new(ManualClock::new(1_000));
        let svc = VolumeService::open(
            store,
            log.clone(),
            clock,
            None,
            VolumeServiceConfig::default(),
        )
        .unwrap();
        svc.create_volume(1, VolumeConfig::default()).unwrap();
        let job_a = JobId::new(1, 1);
        let (sa, _, _) = svc
            .open_session(1, 0, job_a, PlacementEpoch(1), vec![])
            .unwrap();

        let exec = |seq, request| {
            svc.execute(VolumeRequestEnvelope {
                session_id: sa,
                seq,
                request,
            })
        };

        let root_a = match exec(
            1,
            VolumeRequest::Mkdir {
                parent: ROOT_INODE,
                name: "root_a".into(),
                mode: 0o755,
                uid: 0,
                gid: 0,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("expected Attr, got {other:?}"),
        };
        let _src_dir = match exec(
            2,
            VolumeRequest::Mkdir {
                parent: ROOT_INODE,
                name: "src_dir".into(),
                mode: 0o755,
                uid: 0,
                gid: 0,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("expected Attr, got {other:?}"),
        };

        let (ep, ino_start) = match exec(
            3,
            VolumeRequest::AcquireDirLease {
                dir_inode: root_a,
                reserved_ino_count: 8,
            },
        )
        .unwrap()
        {
            VolumeResponse::DirLeaseGranted {
                epoch, ino_start, ..
            } => (epoch, ino_start),
            other => panic!("expected DirLeaseGranted, got {other:?}"),
        };
        let victim_rename = ino_start;
        let victim_unlink = ino_start + 1;
        exec(
            4,
            VolumeRequest::PublishDirBatch {
                dir_inode: root_a,
                epoch: ep,
                ops: vec![
                    DirBatchOp::Mkdir {
                        parent: root_a,
                        inode: victim_rename,
                        name: "victim_rename".into(),
                        mode: 0o755,
                        uid: 0,
                        gid: 0,
                        mtime_unix_ms: 1_001,
                    },
                    DirBatchOp::Mkdir {
                        parent: root_a,
                        inode: victim_unlink,
                        name: "victim_unlink".into(),
                        mode: 0o755,
                        uid: 0,
                        gid: 0,
                        mtime_unix_ms: 1_002,
                    },
                ],
            },
        )
        .unwrap();

        // Replace empty nested directory via Rename.
        exec(
            5,
            VolumeRequest::Rename {
                old_parent: ROOT_INODE,
                old_name: "src_dir".into(),
                new_parent: root_a,
                new_name: "victim_rename".into(),
            },
        )
        .unwrap();

        // Delete empty nested directory via Unlink.
        exec(
            6,
            VolumeRequest::Unlink {
                parent: root_a,
                name: "victim_unlink".into(),
                is_dir: true,
            },
        )
        .unwrap();

        {
            let guard = svc.state.lock().unwrap();
            let vol = &guard.volumes[&1];
            assert!(!vol.dir_leases[&root_a].nested_dirs.contains(&victim_rename));
            assert!(!vol.dir_leases[&root_a].nested_dirs.contains(&victim_unlink));
            assert_eq!(vol.dir_lease_owner_by_inode.get(&victim_rename), None);
            assert_eq!(vol.dir_lease_owner_by_inode.get(&victim_unlink), None);
        }

        let snap = {
            let guard = svc.state.lock().unwrap();
            encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term()).unwrap()
        };
        let (_idx, _term, restored) = decode_service_snapshot(&snap).unwrap();
        let vol = &restored.volumes[&1];
        assert!(!vol.dir_leases[&root_a].nested_dirs.contains(&victim_rename));
        assert!(!vol.dir_leases[&root_a].nested_dirs.contains(&victim_unlink));
        assert_eq!(vol.dir_lease_owner_by_inode.get(&victim_rename), None);
        assert_eq!(vol.dir_lease_owner_by_inode.get(&victim_unlink), None);
    }

    #[test]
    fn rename_dir_with_own_root_lease_out_of_leased_parent_preserves_own_lease() {
        let store = Arc::new(MemoryStore::new());
        let log = Arc::new(ToggleLeaderLog::new());
        let clock = Arc::new(ManualClock::new(1_000));
        let svc = VolumeService::open(
            store,
            log.clone(),
            clock,
            None,
            VolumeServiceConfig::default(),
        )
        .unwrap();
        svc.create_volume(1, VolumeConfig::default()).unwrap();
        let job_a = JobId::new(1, 1);
        let job_b = JobId::new(1, 2);
        let (sa, _, _) = svc
            .open_session(1, 0, job_a, PlacementEpoch(1), vec![])
            .unwrap();
        let (sb, _, _) = svc
            .open_session(1, 0, job_b, PlacementEpoch(1), vec![])
            .unwrap();

        let exec = |session_id, seq, request| {
            svc.execute(VolumeRequestEnvelope {
                session_id,
                seq,
                request,
            })
        };

        let old_root = match exec(
            sa,
            1,
            VolumeRequest::Mkdir {
                parent: ROOT_INODE,
                name: "old_root".into(),
                mode: 0o755,
                uid: 0,
                gid: 0,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("expected Attr, got {other:?}"),
        };
        let own_leased = match exec(
            sa,
            2,
            VolumeRequest::Mkdir {
                parent: old_root,
                name: "own_leased".into(),
                mode: 0o755,
                uid: 0,
                gid: 0,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("expected Attr, got {other:?}"),
        };
        let outside = match exec(
            sa,
            3,
            VolumeRequest::Mkdir {
                parent: ROOT_INODE,
                name: "outside".into(),
                mode: 0o755,
                uid: 0,
                gid: 0,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("expected Attr, got {other:?}"),
        };

        let (old_ep, old_ino_start) = match exec(
            sa,
            4,
            VolumeRequest::AcquireDirLease {
                dir_inode: old_root,
                reserved_ino_count: 8,
            },
        )
        .unwrap()
        {
            VolumeResponse::DirLeaseGranted {
                epoch, ino_start, ..
            } => (epoch, ino_start),
            other => panic!("expected DirLeaseGranted, got {other:?}"),
        };
        let (own_ep, own_ino_start) = match exec(
            sa,
            5,
            VolumeRequest::AcquireDirLease {
                dir_inode: own_leased,
                reserved_ino_count: 8,
            },
        )
        .unwrap()
        {
            VolumeResponse::DirLeaseGranted {
                epoch, ino_start, ..
            } => (epoch, ino_start),
            other => panic!("expected DirLeaseGranted, got {other:?}"),
        };

        let nested_sib = old_ino_start;
        exec(
            sa,
            6,
            VolumeRequest::PublishDirBatch {
                dir_inode: old_root,
                epoch: old_ep,
                ops: vec![DirBatchOp::Mkdir {
                    parent: old_root,
                    inode: nested_sib,
                    name: "nested_sib".into(),
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                    mtime_unix_ms: 1_001,
                }],
            },
        )
        .unwrap();
        let own_nested = own_ino_start;
        exec(
            sa,
            7,
            VolumeRequest::PublishDirBatch {
                dir_inode: own_leased,
                epoch: own_ep,
                ops: vec![DirBatchOp::Mkdir {
                    parent: own_leased,
                    inode: own_nested,
                    name: "own_nested".into(),
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                    mtime_unix_ms: 1_002,
                }],
            },
        )
        .unwrap();

        // Move `own_leased` (which holds its own root lease) out of `old_root`.
        exec(
            sa,
            8,
            VolumeRequest::Rename {
                old_parent: old_root,
                old_name: "own_leased".into(),
                new_parent: outside,
                new_name: "own_leased_moved".into(),
            },
        )
        .unwrap();
        // Move `nested_sib` (which belongs to `old_root`) out of `old_root`.
        exec(
            sa,
            9,
            VolumeRequest::Rename {
                old_parent: old_root,
                old_name: "nested_sib".into(),
                new_parent: outside,
                new_name: "nested_sib_moved".into(),
            },
        )
        .unwrap();

        {
            let guard = svc.state.lock().unwrap();
            let vol = &guard.volumes[&1];
            assert_eq!(
                vol.dir_lease_owner_by_inode.get(&own_leased),
                Some(&own_leased)
            );
            assert_eq!(
                vol.dir_lease_owner_by_inode.get(&own_nested),
                Some(&own_leased)
            );
            assert!(vol.dir_leases.contains_key(&own_leased));
            assert!(!vol.dir_leases[&old_root].nested_dirs.contains(&nested_sib));
            assert_eq!(vol.dir_lease_owner_by_inode.get(&nested_sib), None);
        }

        // Job B sees conflict on `own_leased` (preserved) and NO conflict on `nested_sib` (detached).
        assert!(matches!(
            exec(sb, 1, VolumeRequest::Readdir { dir: own_leased }),
            Err(VolumeError::DirLeasePendingRecall { dir_inode, holder_job_id })
                if dir_inode == own_leased && holder_job_id == job_a
        ));
        assert!(exec(sb, 2, VolumeRequest::Readdir { dir: nested_sib }).is_ok());

        let snap = {
            let guard = svc.state.lock().unwrap();
            encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term()).unwrap()
        };
        let (_idx, _term, restored) = decode_service_snapshot(&snap).unwrap();
        let vol = &restored.volumes[&1];
        assert!(vol.dir_leases.contains_key(&own_leased));
        assert_eq!(
            vol.dir_lease_owner_by_inode.get(&own_leased),
            Some(&own_leased)
        );
        assert_eq!(vol.dir_lease_owner_by_inode.get(&nested_sib), None);
    }

    #[test]
    fn committed_publish_dir_batch_replays_under_smaller_max_dir_batch_ops() {
        use crate::raft_sm::VolumeRaftStateMachine;
        use rvisor_infra_log::raft::StateMachine;

        let store = Arc::new(MemoryStore::new());
        let log = Arc::new(LocalWalVolumeLog::in_memory());
        let clock = Arc::new(ManualClock::new(10_000));
        let cfg_proposer = VolumeServiceConfig {
            max_dir_batch_ops: 10,
            ..VolumeServiceConfig::default()
        };
        let cfg_replayer = VolumeServiceConfig {
            max_dir_batch_ops: 1,
            ..VolumeServiceConfig::default()
        };

        let svc_a = VolumeService::open(
            store.clone(),
            log.clone(),
            clock.clone(),
            None,
            cfg_proposer.clone(),
        )
        .unwrap();
        svc_a.create_volume(1, VolumeConfig::default()).unwrap();
        let job_a = JobId::new(1, 1);
        let (sess, _, _) = svc_a
            .open_session(1, 0, job_a, PlacementEpoch(1), vec![])
            .unwrap();

        let VolumeResponse::DirLeaseGranted {
            epoch, ino_start, ..
        } = svc_a
            .execute(VolumeRequestEnvelope {
                session_id: sess,
                seq: 1,
                request: VolumeRequest::AcquireDirLease {
                    dir_inode: ROOT_INODE,
                    reserved_ino_count: 16,
                },
            })
            .unwrap()
        else {
            panic!("expected DirLeaseGranted");
        };

        let make_batch = |start_idx: u64, prefix: &str| {
            (0..4u64)
                .map(|i| DirBatchOp::CreateFile {
                    parent: ROOT_INODE,
                    inode: ino_start + start_idx + i,
                    name: format!("{prefix}{i}"),
                    mode: 0o644,
                    uid: 0,
                    gid: 0,
                    extents: vec![],
                    size: 0,
                    mtime_unix_ms: 10_000 + i,
                })
                .collect::<Vec<_>>()
        };

        let resp = svc_a
            .execute(VolumeRequestEnvelope {
                session_id: sess,
                seq: 2,
                request: VolumeRequest::PublishDirBatch {
                    dir_inode: ROOT_INODE,
                    epoch,
                    ops: make_batch(0, "file_"),
                },
            })
            .unwrap();
        assert!(matches!(
            resp,
            VolumeResponse::PublishDirBatch { applied: 4 }
        ));

        let snap_a = {
            let guard = svc_a.state.lock().unwrap();
            encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term()).unwrap()
        };
        drop(svc_a);

        // Reopen the same WAL on a node configured with `max_dir_batch_ops = 1`.
        let svc_b =
            VolumeService::open(store, log.clone(), clock, None, cfg_replayer.clone()).unwrap();
        let snap_b = {
            let guard = svc_b.state.lock().unwrap();
            let vol = &guard.volumes[&1];
            for i in 0..4u64 {
                let name = format!("file_{i}");
                assert_eq!(
                    vol.inodes[&ROOT_INODE].entries.get(&name),
                    Some(&(ino_start + i))
                );
                assert_eq!(vol.inodes[&(ino_start + i)].attr.mtime_unix_ms, 10_000 + i);
            }
            encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term()).unwrap()
        };
        assert_eq!(snap_a, snap_b);

        // Also replay every WAL entry through two Raft state machines with differing configs.
        let mut sm_a = VolumeRaftStateMachine::with_config(cfg_proposer);
        let mut sm_b = VolumeRaftStateMachine::with_config(cfg_replayer);
        for entry in log.replay_from(1).unwrap() {
            assert!(
                sm_a.apply(entry.index, LeaderTerm(1), &entry.payload)
                    .is_empty()
            );
            assert!(
                sm_b.apply(entry.index, LeaderTerm(1), &entry.payload)
                    .is_empty()
            );
        }
        assert_eq!(
            sm_a.encode_to_bytes().unwrap(),
            sm_b.encode_to_bytes().unwrap()
        );

        // Fresh admission on Node B (`max_dir_batch_ops = 1`) must still reject a 4-op batch
        // without appending to the WAL.
        let last_idx_before = log.last_index();
        let rejected = svc_b.execute(VolumeRequestEnvelope {
            session_id: sess,
            seq: 3,
            request: VolumeRequest::PublishDirBatch {
                dir_inode: ROOT_INODE,
                epoch,
                ops: make_batch(4, "extra_"),
            },
        });
        assert!(
            matches!(rejected, Err(VolumeError::InvalidArgument(ref msg)) if msg.contains("dir batch has 4 ops, max is 1")),
            "expected InvalidArgument for 4-op batch under cap 1, got: {rejected:?}"
        );
        assert_eq!(log.last_index(), last_idx_before);
    }

    #[test]
    fn committed_recall_deadlines_replay_identically_under_different_recall_silence_ms() {
        use crate::raft_sm::VolumeRaftStateMachine;
        use rvisor_infra_log::raft::StateMachine;

        let store = Arc::new(MemoryStore::new());
        let log = Arc::new(LocalWalVolumeLog::in_memory());
        let clock = Arc::new(ManualClock::new(10_000));
        let cfg_proposer = VolumeServiceConfig {
            recall_silence_ms: 9_000,
            ..VolumeServiceConfig::default()
        };
        let cfg_replayer = VolumeServiceConfig {
            recall_silence_ms: 1_000,
            ..VolumeServiceConfig::default()
        };

        let svc_a = VolumeService::open(
            store.clone(),
            log.clone(),
            clock.clone(),
            None,
            cfg_proposer.clone(),
        )
        .unwrap();
        svc_a.create_volume(1, VolumeConfig::default()).unwrap();
        let job_1 = JobId::new(1, 1);
        let job_2 = JobId::new(1, 2);
        let (s1, _, _) = svc_a
            .open_session(1, 0, job_1, PlacementEpoch(1), vec![])
            .unwrap();
        let (s2, _, _) = svc_a
            .open_session(1, 0, job_2, PlacementEpoch(1), vec![])
            .unwrap();

        let create_file = |sess, seq, name: &str| {
            let VolumeResponse::Attr { attr } = svc_a
                .execute(VolumeRequestEnvelope {
                    session_id: sess,
                    seq,
                    request: VolumeRequest::Create {
                        parent: ROOT_INODE,
                        name: name.into(),
                        mode: 0o644,
                        uid: 0,
                        gid: 0,
                        exclusive: true,
                    },
                })
                .unwrap()
            else {
                panic!("expected Attr");
            };
            attr.inode
        };
        let f_resume = create_file(s1, 1, "f_resume");
        let f_progress = create_file(s1, 2, "f_progress");

        let acquire_excl = |sess, seq, inode| {
            let VolumeResponse::LeaseGranted { epoch, .. } = svc_a
                .execute(VolumeRequestEnvelope {
                    session_id: sess,
                    seq,
                    request: VolumeRequest::AcquireLease {
                        inode,
                        mode: LeaseMode::Exclusive,
                    },
                })
                .unwrap()
            else {
                panic!("expected LeaseGranted");
            };
            epoch
        };
        let _ep_resume = acquire_excl(s1, 3, f_resume);
        let ep_progress = acquire_excl(s1, 4, f_progress);

        // (a) Pause job 1, trigger recall on `f_resume`, then resume job 1 via OpenSession at
        // T=12_000 -> resumed recall deadline must be 12_000 + 9_000 = 21_000.
        svc_a
            .execute(VolumeRequestEnvelope {
                session_id: s1,
                seq: 0,
                request: VolumeRequest::AnnouncePause {
                    job_id: job_1,
                    until_unix_ms: 50_000,
                },
            })
            .unwrap();
        assert!(matches!(
            svc_a
                .execute(VolumeRequestEnvelope {
                    session_id: s2,
                    seq: 1,
                    request: VolumeRequest::AcquireLease {
                        inode: f_resume,
                        mode: LeaseMode::Exclusive,
                    },
                })
                .unwrap(),
            VolumeResponse::LeasePendingRecall { .. }
        ));
        clock.set_ms(12_000);
        let (s1_resumed, _, _) = svc_a
            .open_session(1, 0, job_1, PlacementEpoch(2), vec![])
            .unwrap();

        // (b) Trigger recall on `f_progress` at T=12_000 (initial deadline 21_000), then renew
        // via ReportRecallProgress at T=15_000 -> renewed deadline must be 15_000 + 9_000 = 24_000.
        assert!(matches!(
            svc_a
                .execute(VolumeRequestEnvelope {
                    session_id: s2,
                    seq: 2,
                    request: VolumeRequest::AcquireLease {
                        inode: f_progress,
                        mode: LeaseMode::Exclusive,
                    },
                })
                .unwrap(),
            VolumeResponse::LeasePendingRecall { .. }
        ));
        clock.set_ms(15_000);
        svc_a
            .execute(VolumeRequestEnvelope {
                session_id: s1_resumed,
                seq: 1,
                request: VolumeRequest::ReportRecallProgress {
                    inode: f_progress,
                    epoch: ep_progress,
                    bytes_remaining: 4096,
                },
            })
            .unwrap();

        let (resume_deadline_a, progress_deadline_a, snap_a) = {
            let guard = svc_a.state.lock().unwrap();
            let vol = &guard.volumes[&1];
            let d_resume = vol.file_leases[&f_resume][&job_1]
                .recall
                .as_ref()
                .unwrap()
                .silence_deadline_ms;
            let d_progress = vol.file_leases[&f_progress][&job_1]
                .recall
                .as_ref()
                .unwrap()
                .silence_deadline_ms;
            let snap = encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term())
                .unwrap();
            (d_resume, d_progress, snap)
        };
        assert_eq!(resume_deadline_a, 21_000);
        assert_eq!(progress_deadline_a, 24_000);
        drop(svc_a);

        // Replay the exact same WAL on a node with `recall_silence_ms = 1_000`.
        let svc_b =
            VolumeService::open(store, log.clone(), clock, None, cfg_replayer.clone()).unwrap();
        let (resume_deadline_b, progress_deadline_b, snap_b) = {
            let guard = svc_b.state.lock().unwrap();
            let vol = &guard.volumes[&1];
            let d_resume = vol.file_leases[&f_resume][&job_1]
                .recall
                .as_ref()
                .unwrap()
                .silence_deadline_ms;
            let d_progress = vol.file_leases[&f_progress][&job_1]
                .recall
                .as_ref()
                .unwrap()
                .silence_deadline_ms;
            let snap = encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term())
                .unwrap();
            (d_resume, d_progress, snap)
        };
        assert_eq!(resume_deadline_b, 21_000);
        assert_eq!(progress_deadline_b, 24_000);
        assert_eq!(snap_a, snap_b);

        // Also replay through two Raft state machines with differing configs.
        let mut sm_a = VolumeRaftStateMachine::with_config(cfg_proposer);
        let mut sm_b = VolumeRaftStateMachine::with_config(cfg_replayer);
        for entry in log.replay_from(1).unwrap() {
            assert!(
                sm_a.apply(entry.index, LeaderTerm(1), &entry.payload)
                    .is_empty()
            );
            assert!(
                sm_b.apply(entry.index, LeaderTerm(1), &entry.payload)
                    .is_empty()
            );
        }
        assert_eq!(
            sm_a.file_recall_silence_deadline(1, f_resume, job_1),
            Some(21_000)
        );
        assert_eq!(
            sm_b.file_recall_silence_deadline(1, f_resume, job_1),
            Some(21_000)
        );
        assert_eq!(
            sm_a.file_recall_silence_deadline(1, f_progress, job_1),
            Some(24_000)
        );
        assert_eq!(
            sm_b.file_recall_silence_deadline(1, f_progress, job_1),
            Some(24_000)
        );
        assert_eq!(
            sm_a.encode_to_bytes().unwrap(),
            sm_b.encode_to_bytes().unwrap()
        );
    }

    #[test]
    fn committed_session_dedup_entries_replay_identically_under_smaller_cap() {
        use crate::raft_sm::VolumeRaftStateMachine;
        use rvisor_infra_log::raft::StateMachine;

        let store = Arc::new(MemoryStore::new());
        let log = Arc::new(LocalWalVolumeLog::in_memory());
        let clock = Arc::new(ManualClock::new(1_000));
        let cfg_proposer = VolumeServiceConfig {
            max_session_dedup_entries: 6,
            ..VolumeServiceConfig::default()
        };
        let cfg_replayer = VolumeServiceConfig {
            max_session_dedup_entries: 2,
            ..VolumeServiceConfig::default()
        };

        let svc_a = VolumeService::open(
            store.clone(),
            log.clone(),
            clock.clone(),
            None,
            cfg_proposer.clone(),
        )
        .unwrap();
        svc_a.create_volume(1, VolumeConfig::default()).unwrap();
        let job_1 = JobId::new(1, 1);
        let (sess, _, _) = svc_a
            .open_session(1, 0, job_1, PlacementEpoch(1), vec![])
            .unwrap();

        for seq in 1..=6u64 {
            svc_a
                .execute(VolumeRequestEnvelope {
                    session_id: sess,
                    seq,
                    request: VolumeRequest::Create {
                        parent: ROOT_INODE,
                        name: format!("f{seq}"),
                        mode: 0o644,
                        uid: 0,
                        gid: 0,
                        exclusive: true,
                    },
                })
                .unwrap();
        }

        let (seqs_a, snap_a) = {
            let guard = svc_a.state.lock().unwrap();
            let seqs: Vec<u64> = guard.active_sessions[&(1, job_1)]
                .applied_seqs
                .keys()
                .copied()
                .collect();
            let snap = encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term())
                .unwrap();
            (seqs, snap)
        };
        assert_eq!(seqs_a, vec![1, 2, 3, 4, 5, 6]);
        drop(svc_a);

        // Replay the same WAL on a node configured with `max_session_dedup_entries = 2`.
        let svc_b =
            VolumeService::open(store, log.clone(), clock, None, cfg_replayer.clone()).unwrap();
        let (seqs_b, snap_b) = {
            let guard = svc_b.state.lock().unwrap();
            let seqs: Vec<u64> = guard.active_sessions[&(1, job_1)]
                .applied_seqs
                .keys()
                .copied()
                .collect();
            let snap = encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term())
                .unwrap();
            (seqs, snap)
        };
        assert_eq!(seqs_b, vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(snap_a, snap_b);

        // Also replay through two Raft state machines with differing configs.
        let mut sm_a = VolumeRaftStateMachine::with_config(cfg_proposer);
        let mut sm_b = VolumeRaftStateMachine::with_config(cfg_replayer);
        for entry in log.replay_from(1).unwrap() {
            assert!(
                sm_a.apply(entry.index, LeaderTerm(1), &entry.payload)
                    .is_empty()
            );
            assert!(
                sm_b.apply(entry.index, LeaderTerm(1), &entry.payload)
                    .is_empty()
            );
        }
        assert_eq!(sm_a.session_applied_seq_count(1, job_1), Some(6));
        assert_eq!(sm_b.session_applied_seq_count(1, job_1), Some(6));
        assert_eq!(
            sm_a.encode_to_bytes().unwrap(),
            sm_b.encode_to_bytes().unwrap()
        );
    }

    #[test]
    fn log_command_rejects_v5_and_roundtrips_v6_deterministic_fields() {
        let open_cmd = LogCommand::OpenSession {
            volume_id: 7,
            tenant_id: 3,
            job_id: JobId::new(1, 9),
            placement_epoch: PlacementEpoch(4),
            client_instance: 55,
            now_unix_ms: 10_000,
            resumed_recall_deadline_ms: 19_000,
            held_leases: vec![],
        };
        let open_bytes = open_cmd.encode().unwrap();
        assert_eq!(
            u16::from_le_bytes([open_bytes[0], open_bytes[1]]),
            LOG_CMD_VERSION
        );
        match LogCommand::decode(&open_bytes).unwrap() {
            LogCommand::OpenSession {
                volume_id,
                resumed_recall_deadline_ms,
                ..
            } => {
                assert_eq!(volume_id, 7);
                assert_eq!(resumed_recall_deadline_ms, 19_000);
            }
            other => panic!("expected OpenSession, got {other:?}"),
        }

        let op_cmd = LogCommand::SessionOp {
            session_id: 11,
            seq: 2,
            now_unix_ms: 15_000,
            recall_deadline_ms: 24_000,
            max_session_dedup_entries: 6,
            request: VolumeRequest::ReportRecallProgress {
                inode: 42,
                epoch: 3,
                bytes_remaining: 512,
            },
        };
        let op_bytes = op_cmd.encode().unwrap();
        match LogCommand::decode(&op_bytes).unwrap() {
            LogCommand::SessionOp {
                session_id,
                seq,
                now_unix_ms,
                recall_deadline_ms,
                max_session_dedup_entries,
                ..
            } => {
                assert_eq!(session_id, 11);
                assert_eq!(seq, 2);
                assert_eq!(now_unix_ms, 15_000);
                assert_eq!(recall_deadline_ms, 24_000);
                assert_eq!(max_session_dedup_entries, 6);
            }
            other => panic!("expected SessionOp, got {other:?}"),
        }

        let mut legacy_v5 = open_bytes;
        legacy_v5[..2].copy_from_slice(&5u16.to_le_bytes());
        assert!(matches!(
            LogCommand::decode(&legacy_v5),
            Err(VolumeError::Wire(WireError::UnsupportedVersion(5)))
        ));
    }
}
