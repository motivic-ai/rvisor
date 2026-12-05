//! Per-volume replicated metadata state machine.
//!
//! All state mutations pass through [`VolumeLog`] before updating in-memory state so restarts
//! and leader failovers replay deterministically. Copy-on-write [`VolumeTreeNode`](rvisor_blob::IndexKind::VolumeTreeNode)
//! index blobs keep live volumes and snapshots discoverable as garbage-collection roots from
//! envelopes alone.

mod apply;
mod apply_ops;
mod command;
mod execute;
mod execute_ops;
mod snapshot;
mod state;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use rvisor_blob::BlobStore;
use rvisor_protocol::{BlobId, JobId, PlacementEpoch};

use self::apply::apply_log_command;
use self::command::{LogCommand, read_inode_bytes};
use self::snapshot::{
    MAX_SNAPSHOT_SYNC_RETRIES, decode_service_snapshot, hydrate_cow_trees_from_store,
    load_service_state_from_log,
};
use self::state::ServiceState;
use crate::bucket::ExternalObjectStore;
use crate::clock::{Clock, SystemClock};
use crate::error::VolumeError;
use crate::log::VolumeLog;
use crate::proto::{
    ByteRangeLock, InodeId, RecallNotice, SnapshotId, VolumeGcRoots, VolumeId, VolumeRequest,
    VolumeRequestEnvelope, VolumeResponse,
};
use crate::tree::{TreeInode, VolumeTreeSnapshot};

pub(crate) use self::snapshot::{
    ApplyError, FrozenVolumeSnapshot, VolumeStateMachineCore, validate_log_command_payload,
    validate_snapshot_bytes,
};
pub use self::snapshot::{VOLUME_RAFT_SNAPSHOT_MAGIC, VOLUME_RAFT_SNAPSHOT_VERSION};

pub(super) const DEFAULT_FLUSH_THRESHOLD_OPS: u32 = 64;

/// Maximum number of immutable snapshot inode tables retained in [`VolumeService::snapshot_tree_cache`].
const MAX_SNAPSHOT_TREE_CACHE: usize = 64;

/// Bounded FIFO cache of immutable snapshot inode tables loaded from `BlobStore`.
struct SnapshotTreeCache {
    entries: HashMap<BlobId, Arc<BTreeMap<InodeId, TreeInode>>>,
    order: VecDeque<BlobId>,
}

impl SnapshotTreeCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&self, key: &BlobId) -> Option<Arc<BTreeMap<InodeId, TreeInode>>> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: BlobId, val: Arc<BTreeMap<InodeId, TreeInode>>) {
        if self.entries.contains_key(&key) {
            return;
        }
        while self.entries.len() >= MAX_SNAPSHOT_TREE_CACHE {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(key);
        self.entries.insert(key, val);
    }
}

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

/// Replicated per-volume metadata service.
pub struct VolumeService {
    store: Arc<dyn BlobStore>,
    log: Arc<dyn VolumeLog>,
    clock: Arc<dyn Clock>,
    external_store: Option<Arc<dyn ExternalObjectStore>>,
    config: VolumeServiceConfig,
    state: Mutex<ServiceState>,
    condvar: Condvar,
    /// Monotonic generation counter + condvar signaled whenever any recall notice is enqueued,
    /// waking long-poll `WaitRecalls` callers without holding `state` across `wait_timeout`.
    recall_notify: (Mutex<u64>, Condvar),
    /// Cache of immutable snapshot inode tables loaded from `BlobStore` for read-only snapshot
    /// sessions (`OpenSnapshotSession`), capped at [`MAX_SNAPSHOT_TREE_CACHE`].
    snapshot_tree_cache: Mutex<SnapshotTreeCache>,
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
            recall_notify: (Mutex::new(0), Condvar::new()),
            snapshot_tree_cache: Mutex::new(SnapshotTreeCache::new()),
            last_synced_log_index: AtomicU64::new(initial_applied),
            last_synced_term: AtomicU64::new(0),
        })
    }

    /// Return any fatal state-machine error reported by the underlying log (such as an
    /// undecodable committed Raft record).
    pub fn fatal_error(&self) -> Option<String> {
        self.log.fatal_error()
    }

    pub(super) fn check_not_fatal(&self) -> Result<(), VolumeError> {
        if let Some(msg) = self.log.fatal_error() {
            return Err(VolumeError::CorruptLog(msg));
        }
        Ok(())
    }

    /// Increment the recall generation counter and wake all `WaitRecalls` long-poll waiters.
    pub(super) fn notify_recalls(&self) {
        let (lock, cv) = &self.recall_notify;
        let mut generation = lock.lock().unwrap_or_else(|e| e.into_inner());
        *generation = generation.wrapping_add(1);
        cv.notify_all();
    }

    /// Load (or fetch from cache) the immutable inode table for a pinned `snapshot_root`.
    /// Verifies that the loaded snapshot belongs to `expected_volume_id`.
    pub(super) fn load_snapshot_inodes(
        &self,
        expected_volume_id: VolumeId,
        snapshot_root: BlobId,
    ) -> Result<Arc<BTreeMap<InodeId, TreeInode>>, VolumeError> {
        if let Some(cached) = self
            .snapshot_tree_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&snapshot_root)
        {
            return Ok(cached);
        }
        let (snap, _cow) = VolumeTreeSnapshot::load(&*self.store, snapshot_root).map_err(|_| {
            VolumeError::NotFound(format!(
                "snapshot {snapshot_root:?} for volume {expected_volume_id}"
            ))
        })?;
        if snap.volume_id != expected_volume_id {
            return Err(VolumeError::NotFound(format!(
                "snapshot {snapshot_root:?} for volume {expected_volume_id}"
            )));
        }
        let inodes = Arc::new(snap.inodes);
        self.snapshot_tree_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(snapshot_root, Arc::clone(&inodes));
        Ok(inodes)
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
                    self.notify_recalls();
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
                self.notify_recalls();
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

    pub(super) fn ensure_leader_synced(&self) -> Result<(), VolumeError> {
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

    /// Return all garbage-collection roots (`committed_root` + historical snapshots + unflushed
    /// tail blobs) for `volume_id`.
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
}
