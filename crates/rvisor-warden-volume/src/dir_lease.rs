//! Client-side directory lease manager with batched namespace mutations (`B:F15.2`).
//!
//! Acquires directory leases carrying a reserved inode range `[ino_start .. ino_start + count)`,
//! executes local `create`, `mkdir`, and `unlink` operations (including nested subdirectories
//! created under the lease) with ZERO per-operation service RPCs, enforces configurable
//! `max_batch_ops` and `max_batch_age` bounds, and NEVER holds any local mutex across a
//! [`crate::VolumeTransport`] RPC (preventing opposed-rename deadlocks).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::error::VolumeClientError;
use crate::proto::{
    DirBatchOp, DirEntry, DirLeaseEpoch, FileKind, InodeAttr, InodeId, OwnershipMap,
};

/// Maximum operations allowed in a single `PublishDirBatch` RPC (matches server limit).
pub const MAX_SERVER_DIR_BATCH_OPS: usize = 1024;

/// Configuration for client-side directory lease batching.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DirLeaseConfig {
    /// Number of reserved inode IDs requested when acquiring a directory lease.
    pub reserved_ino_count: u32,
    /// Maximum pending mutations accumulated before proactively flushing a batch.
    pub max_batch_ops: usize,
    /// Maximum age of the oldest pending mutation before flushing a batch.
    pub max_batch_age: Duration,
}

impl Default for DirLeaseConfig {
    fn default() -> Self {
        Self {
            reserved_ino_count: 1024,
            max_batch_ops: 256,
            max_batch_age: Duration::from_millis(500),
        }
    }
}

impl DirLeaseConfig {
    /// Effective per-RPC batch cap clamped to `1..=MAX_SERVER_DIR_BATCH_OPS`.
    pub fn effective_max_batch_ops(&self) -> usize {
        self.max_batch_ops.clamp(1, MAX_SERVER_DIR_BATCH_OPS)
    }
}

/// Local directory overlay entry shadowing service state while a directory lease is held.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LocalDirEntry {
    Present(InodeAttr),
    Tombstone,
}

/// Snapshot of a single active directory lease for manifest serialization.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotDirLease {
    pub root_dir: InodeId,
    pub epoch: DirLeaseEpoch,
    pub next_ino: InodeId,
    pub ino_end: InodeId,
    pub ownership: OwnershipMap,
    pub nested_dirs: Vec<InodeId>,
    pub pending_ops: Vec<DirBatchOp>,
}

#[derive(Clone, Copy)]
pub(crate) enum NewEntry<'a> {
    File,
    Directory,
    Symlink(&'a [u8]),
}

/// Per-leased-directory client state.
#[derive(Clone, Debug)]
struct DirLeaseEntry {
    root_dir: InodeId,
    epoch: DirLeaseEpoch,
    next_ino: InodeId,
    ino_end: InodeId,
    ownership: OwnershipMap,
    nested_dirs: HashSet<InodeId>,
    /// Nested directories created locally during this lease whose full entry set is
    /// authoritatively tracked in `local_entries` for the lifetime of the active lease
    /// (even after `PublishDirBatch` flushes them to the server).
    complete_dirs: HashSet<InodeId>,
    pending_ops: Vec<DirBatchOp>,
    batch_started_at: Option<Instant>,
    local_entries: HashMap<InodeId, BTreeMap<String, LocalDirEntry>>,
    /// Published directory inodes whose overlay `InodeAttr` (e.g., `nlink`, `mtime`) was
    /// mutated by a committed `PublishDirBatch` and must be refreshed from the volume service
    /// on the next `lookup` (`#2305`).
    stale_dir_attrs: HashSet<InodeId>,
    /// Monotonic flush generation recorded whenever `complete_flush_batch` commits ops on this
    /// lease, used to reject stale `Lookup`/`Setattr` replies that raced with a newer batch.
    flush_gen: u64,
    /// Non-zero while a recall or inode-range replenishment is draining `pending_ops` before
    /// releasing this lease; blocks new local mutations so none are buffered after the flush.
    draining: usize,
}

impl DirLeaseEntry {
    fn remaining_inodes(&self) -> u64 {
        self.ino_end.saturating_sub(self.next_ino)
    }

    fn batch_expired(&self, max_age: Duration, now: Instant) -> bool {
        !self.pending_ops.is_empty()
            && self
                .batch_started_at
                .is_some_and(|started| now.saturating_duration_since(started) >= max_age)
    }

    /// Collect `root` and every descendant directory inode reachable from `root` in
    /// `self.local_entries` (cycle-safe) and remove all of them from `nested_dirs`,
    /// `complete_dirs`, and `local_entries`.
    fn detach_dir_subtree(&mut self, root: InodeId) -> Vec<InodeId> {
        let mut detached = Vec::new();
        let mut visited = HashSet::new();
        let mut stack = vec![root];
        while let Some(dir_ino) = stack.pop() {
            if !visited.insert(dir_ino) {
                continue;
            }
            detached.push(dir_ino);
            if let Some(children) = self.local_entries.get(&dir_ino) {
                for child in children.values() {
                    if let LocalDirEntry::Present(attr) = child
                        && attr.kind == FileKind::Directory
                    {
                        stack.push(attr.inode);
                    }
                }
            }
        }
        for &dir_ino in &detached {
            self.nested_dirs.remove(&dir_ino);
            self.complete_dirs.remove(&dir_ino);
            self.local_entries.remove(&dir_ino);
            self.stale_dir_attrs.remove(&dir_ino);
        }
        detached
    }
}

/// Result of attempting a local `create` or `mkdir` under [`DirLeaseManager`].
#[derive(Clone, Debug)]
pub enum LocalMutationOutcome {
    /// Parent directory is not covered by any active directory lease.
    NotLeased,
    /// Covering directory lease is currently draining for recall or replenishment.
    Draining { root_dir: InodeId },
    /// Pending batch reached `max_batch_ops` or `max_batch_age` and must be flushed before
    /// recording another operation.
    NeedsFlush { root_dir: InodeId },
    /// An existing directory lease does not establish whether this name predates the lease.
    CheckName { epoch: DirLeaseEpoch },
    /// Reserved inode range is exhausted; caller must flush, release, and re-acquire lease.
    NeedsInodeReplenish {
        root_dir: InodeId,
        epoch: DirLeaseEpoch,
    },
    /// Operation completed 100% locally with zero RPCs.
    Done {
        attr: InodeAttr,
        root_dir: InodeId,
        hit_batch_cap: bool,
    },
    /// Local validation error (e.g., `AlreadyExists`).
    Err(VolumeClientError),
}

/// Result of attempting a local `unlink` under [`DirLeaseManager`].
#[derive(Clone, Debug)]
pub enum LocalUnlinkOutcome {
    /// Parent directory is not covered by any active directory lease.
    NotLeased,
    /// Covering directory lease is currently draining for recall or replenishment.
    Draining { root_dir: InodeId },
    /// Pending batch reached `max_batch_ops` or `max_batch_age` and must be flushed first.
    NeedsFlush { root_dir: InodeId },
    /// Unlink queued locally with zero RPCs.
    Done {
        root_dir: InodeId,
        unlinked_local_inode: Option<InodeId>,
        hit_batch_cap: bool,
    },
    /// Local validation error (e.g., `NotFound`, `NotEmpty`, `IsDir`, `NotDir`).
    Err(VolumeClientError),
}

/// Result of consulting the local directory-lease overlay on `lookup`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LocalLookupResult {
    Hit(InodeAttr),
    Tombstoned,
    UnpublishedParentMiss,
    Miss,
}

/// Drained batch chunk ready to upload and submit via `PublishDirBatch` with NO mutex held.
pub struct DrainedDirBatch<'a> {
    pub root_dir: InodeId,
    pub epoch: DirLeaseEpoch,
    pub ops: Vec<DirBatchOp>,
    pub has_more: bool,
    _flush_guard: FlushRootGuard<'a>,
}

/// RAII guard marking a directory lease epoch as draining so concurrent local mutations cannot
/// queue new ops between `flush_dir_batch` and `remove_lease_if_epoch`.
pub struct DirDrainGuard<'a> {
    state: &'a Mutex<DirLeaseState>,
    root_dir: InodeId,
    epoch: DirLeaseEpoch,
}

impl Drop for DirDrainGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = st.leases.get_mut(&self.root_dir)
            && entry.epoch == self.epoch
        {
            entry.draining = entry.draining.saturating_sub(1);
        }
    }
}

/// RAII guard clearing `flushing_roots` and notifying waiters on drop (even on error/panic).
struct FlushRootGuard<'a> {
    state: &'a Mutex<DirLeaseState>,
    cv: &'a Condvar,
    root_dir: InodeId,
}

impl Drop for FlushRootGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(unaccounted_ops) = st.in_flight_flush_ops.remove(&self.root_dir) {
            DirLeaseManager::record_discarded(&mut st, self.root_dir, unaccounted_ops);
        }
        st.flushing_roots.remove(&self.root_dir);
        self.cv.notify_all();
    }
}

#[derive(Default)]
struct DirLeaseState {
    leases: HashMap<InodeId, DirLeaseEntry>,
    dir_to_root: HashMap<InodeId, InodeId>,
    unpublished_files: HashMap<InodeId, InodeId>,
    unpublished_dirs: HashSet<InodeId>,
    flushing_roots: HashSet<InodeId>,
    in_flight_flush_ops: HashMap<InodeId, usize>,
    flush_gen: u64,
    discarded_ops_total: usize,
    unreported_discarded_ops: usize,
    unreported_discarded_roots: Vec<InodeId>,
}

/// Thread-safe client directory lease manager.
///
/// Enforces the blocking-point invariant: no internal mutex is ever held across a network,
/// ring, or blob upload call.
pub struct DirLeaseManager {
    config: DirLeaseConfig,
    state: Mutex<DirLeaseState>,
    flush_cv: Condvar,
}

impl DirLeaseManager {
    /// Construct a new directory lease manager with `config`.
    pub fn new(config: DirLeaseConfig) -> Self {
        Self {
            config,
            state: Mutex::new(DirLeaseState::default()),
            flush_cv: Condvar::new(),
        }
    }

    /// Active directory-lease configuration.
    pub const fn config(&self) -> DirLeaseConfig {
        self.config
    }

    /// Return the root leased directory covering `dir_inode` (itself or an ancestor).
    pub fn root_for_dir(&self, dir_inode: InodeId) -> Option<InodeId> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.dir_to_root.get(&dir_inode).copied()
    }

    /// Return the active lease epoch for `dir_inode` (or its covering root leased directory).
    pub fn lease_epoch_for_dir(&self, dir_inode: InodeId) -> Option<DirLeaseEpoch> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let root = st.dir_to_root.get(&dir_inode).copied()?;
        st.leases.get(&root).map(|e| e.epoch)
    }

    /// Returns `true` if any directory lease is currently held locally.
    pub fn has_any_lease(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !st.leases.is_empty()
    }

    /// If `file_inode` was created locally under a directory lease and has not yet been
    /// published to the service, returns the root leased directory inode that owns its batch.
    pub fn unpublished_file_root(&self, file_inode: InodeId) -> Option<InodeId> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.unpublished_files.get(&file_inode).copied()
    }

    /// If `file_inode` is an unpublished file under a directory lease, wait until any in-flight
    /// batch flush for its root directory completes, then re-check whether `file_inode` is still
    /// unpublished. If it is, run `f(root_dir)` while preventing any new flush of `root_dir` from
    /// starting until `f` returns; otherwise return `None`.
    pub fn with_unpublished_file_unflushed<R>(
        &self,
        file_inode: InodeId,
        f: impl FnOnce(InodeId) -> R,
    ) -> Option<R> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let root_dir = *st.unpublished_files.get(&file_inode)?;
            if st.flushing_roots.contains(&root_dir) {
                st = self.flush_cv.wait(st).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            return Some(f(root_dir));
        }
    }

    /// Returns `true` if `dir_inode` was created locally under a directory lease and has not
    /// yet been flushed to the service.
    pub fn is_unpublished_dir(&self, dir_inode: InodeId) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.unpublished_dirs.contains(&dir_inode)
    }

    /// Number of currently queued pending mutations for `root_dir`.
    pub fn pending_op_count(&self, dir_inode: InodeId) -> usize {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(&root) = st.dir_to_root.get(&dir_inode) else {
            return 0;
        };
        st.leases
            .get(&root)
            .map(|e| e.pending_ops.len())
            .unwrap_or(0)
    }

    /// Return canonically sorted root directory inodes holding a directory lease whose pending
    /// batch is empty, not currently flushing, and not draining.
    pub fn empty_batch_lease_roots(&self) -> Vec<InodeId> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut roots: Vec<InodeId> = st
            .leases
            .values()
            .filter(|e| {
                e.pending_ops.is_empty()
                    && e.draining == 0
                    && !st.flushing_roots.contains(&e.root_dir)
            })
            .map(|e| e.root_dir)
            .collect();
        roots.sort_unstable();
        roots
    }

    /// Atomically remove the directory lease on `root_dir` if its pending batch is empty, it is
    /// neither flushing nor draining, and `can_remove(epoch)` returns `true`.
    pub fn try_remove_if_empty_batch(
        &self,
        root_dir: InodeId,
        can_remove: impl FnOnce(DirLeaseEpoch) -> bool,
    ) -> Option<(DirLeaseEpoch, Vec<InodeId>)> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let epoch = {
            let entry = st.leases.get(&root_dir)?;
            if !entry.pending_ops.is_empty()
                || entry.draining > 0
                || st.flushing_roots.contains(&root_dir)
            {
                return None;
            }
            entry.epoch
        };
        if !can_remove(epoch) {
            return None;
        }
        let removed_files = Self::remove_lease_locked(&mut st, root_dir);
        Some((epoch, removed_files))
    }

    /// Return canonically sorted root directory inodes that currently hold pending batched ops
    /// or have a batch flush in flight.
    pub fn pending_batch_roots(&self) -> Vec<InodeId> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut roots: Vec<InodeId> = st
            .leases
            .values()
            .filter(|e| !e.pending_ops.is_empty())
            .map(|e| e.root_dir)
            .chain(st.flushing_roots.iter().copied())
            .collect();
        roots.sort_unstable();
        roots.dedup();
        roots
    }

    /// Total pending batched operations queued across all active directory leases, including
    /// operations currently in flight inside a batch flush.
    pub fn total_pending_ops(&self) -> usize {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let queued: usize = st.leases.values().map(|e| e.pending_ops.len()).sum();
        let in_flight: usize = st.in_flight_flush_ops.values().copied().sum();
        queued.saturating_add(in_flight)
    }

    /// Monotonic total of unpublished batched directory operations discarded so far.
    pub fn discarded_ops_total(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .discarded_ops_total
    }

    /// Return an error describing unpublished directory-batch operations discarded since
    /// the last [`Self::take_discarded_error`], if any.
    pub fn discarded_error(&self) -> Option<VolumeClientError> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        format_discarded_dir_ops_error(st.unreported_discarded_ops, &st.unreported_discarded_roots)
    }

    /// Return and clear any error describing discarded unpublished directory-batch operations.
    pub fn take_discarded_error(&self) -> Option<VolumeClientError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let ops = core::mem::take(&mut st.unreported_discarded_ops);
        let roots = core::mem::take(&mut st.unreported_discarded_roots);
        format_discarded_dir_ops_error(ops, &roots)
    }

    fn record_discarded(st: &mut DirLeaseState, root_dir: InodeId, op_count: usize) {
        if op_count == 0 {
            return;
        }
        st.discarded_ops_total = st.discarded_ops_total.saturating_add(op_count);
        st.unreported_discarded_ops = st.unreported_discarded_ops.saturating_add(op_count);
        if !st.unreported_discarded_roots.contains(&root_dir) {
            st.unreported_discarded_roots.push(root_dir);
            st.unreported_discarded_roots.sort_unstable();
        }
    }

    /// Mark the directory lease for `(dir_inode, epoch)` as draining so no new local mutations
    /// can be buffered while its pending batch is flushed and the lease is released.
    pub fn begin_drain(
        &self,
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
    ) -> Option<DirDrainGuard<'_>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let root_dir = st.dir_to_root.get(&dir_inode).copied()?;
        let entry = st.leases.get_mut(&root_dir)?;
        if entry.epoch != epoch {
            return None;
        }
        entry.draining += 1;
        Some(DirDrainGuard {
            state: &self.state,
            root_dir,
            epoch,
        })
    }

    /// Install a freshly granted directory lease carrying reserved inode range
    /// `[ino_start .. ino_start + ino_count)`.
    ///
    /// Ignores duplicate or stale installs whose epoch is `<=` an already-installed lease on
    /// `root_dir` so concurrent idempotent `AcquireDirLease` replies never wipe out buffered ops.
    pub fn install_lease(
        &self,
        root_dir: InodeId,
        epoch: DirLeaseEpoch,
        ino_start: InodeId,
        ino_count: u32,
        ownership: OwnershipMap,
    ) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st
            .leases
            .get(&root_dir)
            .is_some_and(|existing| existing.epoch >= epoch)
        {
            return;
        }
        if st.leases.contains_key(&root_dir) {
            let _ = Self::remove_lease_locked(&mut st, root_dir);
        }
        let ino_end = ino_start.saturating_add(u64::from(ino_count));
        st.leases.insert(
            root_dir,
            DirLeaseEntry {
                root_dir,
                epoch,
                ownership,
                next_ino: ino_start,
                ino_end,
                nested_dirs: HashSet::new(),
                complete_dirs: HashSet::new(),
                pending_ops: Vec::new(),
                batch_started_at: None,
                local_entries: HashMap::new(),
                stale_dir_attrs: HashSet::new(),
                flush_gen: 0,
                draining: 0,
            },
        );
        st.dir_to_root.insert(root_dir, root_dir);
    }

    /// Attempt to create a file locally under an active directory lease with zero RPCs.
    pub fn try_create_local(
        &self,
        parent: InodeId,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
        now_unix_ms: u64,
    ) -> LocalMutationOutcome {
        self.try_create_entry(
            parent,
            name,
            mode,
            uid,
            gid,
            now_unix_ms,
            NewEntry::File,
            None,
            |_, _| {},
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_create_entry(
        &self,
        parent: InodeId,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
        now_unix_ms: u64,
        kind: NewEntry<'_>,
        absent_at_epoch: Option<DirLeaseEpoch>,
        cache_created: impl FnOnce(&InodeAttr, InodeId),
    ) -> LocalMutationOutcome {
        if let Err(err) = validate_entry_name(name) {
            return LocalMutationOutcome::Err(err);
        }
        let max_ops = self.config.effective_max_batch_ops();
        let now = Instant::now();

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(&root_dir) = st.dir_to_root.get(&parent) else {
            return LocalMutationOutcome::NotLeased;
        };
        let Some(entry) = st.leases.get_mut(&root_dir) else {
            return LocalMutationOutcome::NotLeased;
        };
        if entry.draining > 0 {
            return LocalMutationOutcome::Draining { root_dir };
        }

        if entry.pending_ops.len() >= max_ops || entry.batch_expired(self.config.max_batch_age, now)
        {
            return LocalMutationOutcome::NeedsFlush { root_dir };
        }
        if entry.remaining_inodes() == 0 {
            return LocalMutationOutcome::NeedsInodeReplenish {
                root_dir,
                epoch: entry.epoch,
            };
        }

        match entry
            .local_entries
            .get(&parent)
            .and_then(|entries| entries.get(name))
        {
            Some(LocalDirEntry::Present(_)) => {
                return LocalMutationOutcome::Err(VolumeClientError::AlreadyExists(format!(
                    "{parent}/{name}"
                )));
            }
            None if matches!(kind, NewEntry::Symlink(_))
                && !entry.complete_dirs.contains(&parent)
                && absent_at_epoch != Some(entry.epoch) =>
            {
                return LocalMutationOutcome::CheckName { epoch: entry.epoch };
            }
            _ => {}
        }

        let owner = match entry.ownership.map_to_canonical(uid, gid) {
            Ok(owner) => owner,
            Err(error) => return LocalMutationOutcome::Err(error),
        };
        let ino = entry.next_ino;
        entry.next_ino += 1;

        let attr = InodeAttr {
            symlink_target: match kind {
                NewEntry::Symlink(target) => Some(target.to_vec()),
                _ => None,
            },
            inode: ino,
            parent,
            kind: match kind {
                NewEntry::Directory => FileKind::Directory,
                NewEntry::Symlink(_) => FileKind::Symlink,
                NewEntry::File => FileKind::Regular,
            },
            mode,
            uid: owner.0,
            gid: owner.1,
            size: match kind {
                NewEntry::Symlink(target) => target.len() as u64,
                _ => 0,
            },
            mtime_unix_ms: now_unix_ms,
            atime_unix_ms: now_unix_ms,
            nlink: if matches!(kind, NewEntry::Directory) {
                2
            } else {
                1
            },
        };

        if entry.pending_ops.is_empty() {
            entry.batch_started_at = Some(now);
        }
        entry.pending_ops.push(match kind {
            NewEntry::Directory => DirBatchOp::Mkdir {
                parent,
                inode: ino,
                name: name.to_owned(),
                mode,
                uid,
                gid,
                mtime_unix_ms: now_unix_ms,
            },
            NewEntry::Symlink(target) => DirBatchOp::Symlink {
                parent,
                inode: ino,
                name: name.to_owned(),
                target: target.to_vec(),
                mode,
                uid,
                gid,
                mtime_unix_ms: now_unix_ms,
            },
            NewEntry::File => DirBatchOp::CreateFile {
                parent,
                inode: ino,
                name: name.to_owned(),
                mode,
                uid,
                gid,
                extents: Vec::new(),
                size: 0,
                mtime_unix_ms: now_unix_ms,
            },
        });
        entry
            .local_entries
            .entry(parent)
            .or_default()
            .insert(name.to_owned(), LocalDirEntry::Present(attr.clone()));

        let hit_batch_cap = entry.pending_ops.len() >= max_ops;
        if matches!(kind, NewEntry::Directory) {
            entry.nested_dirs.insert(ino);
            entry.complete_dirs.insert(ino);
            entry.local_entries.entry(ino).or_default();
            st.dir_to_root.insert(ino, root_dir);
            st.unpublished_dirs.insert(ino);
        } else {
            st.unpublished_files.insert(ino, root_dir);
        }
        // Publish the cache entry before releasing the mutex that admits a flush.
        cache_created(&attr, root_dir);

        LocalMutationOutcome::Done {
            attr,
            root_dir,
            hit_batch_cap,
        }
    }

    /// Attempt to create a nested directory locally under an active directory lease.
    ///
    /// Nested directories inherit the parent's directory lease until published (`B:F15.2`).
    pub fn try_mkdir_local(
        &self,
        parent: InodeId,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
        now_unix_ms: u64,
    ) -> LocalMutationOutcome {
        self.try_create_entry(
            parent,
            name,
            mode,
            uid,
            gid,
            now_unix_ms,
            NewEntry::Directory,
            None,
            |_, _| {},
        )
    }

    /// Attempt to unlink a file or empty directory locally under an active directory lease.
    pub fn try_unlink_local(
        &self,
        parent: InodeId,
        name: &str,
        is_dir: bool,
    ) -> LocalUnlinkOutcome {
        if let Err(err) = validate_entry_name(name) {
            return LocalUnlinkOutcome::Err(err);
        }
        let max_ops = self.config.effective_max_batch_ops();
        let now = Instant::now();

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(&root_dir) = st.dir_to_root.get(&parent) else {
            return LocalUnlinkOutcome::NotLeased;
        };
        let parent_is_unpublished = st.unpublished_dirs.contains(&parent);
        let Some(entry) = st.leases.get_mut(&root_dir) else {
            return LocalUnlinkOutcome::NotLeased;
        };
        if entry.draining > 0 {
            return LocalUnlinkOutcome::Draining { root_dir };
        }
        let parent_is_complete = parent_is_unpublished || entry.complete_dirs.contains(&parent);

        if entry.pending_ops.len() >= max_ops || entry.batch_expired(self.config.max_batch_age, now)
        {
            return LocalUnlinkOutcome::NeedsFlush { root_dir };
        }

        let existing = entry
            .local_entries
            .get(&parent)
            .and_then(|m| m.get(name))
            .cloned();

        let mut unlinked_local_inode = None;
        match existing {
            Some(LocalDirEntry::Tombstone) => {
                return LocalUnlinkOutcome::Err(VolumeClientError::NotFound(format!(
                    "{parent}/{name}"
                )));
            }
            Some(LocalDirEntry::Present(attr)) => {
                if is_dir && attr.kind != FileKind::Directory {
                    return LocalUnlinkOutcome::Err(VolumeClientError::NotDir(attr.inode));
                }
                if !is_dir && attr.kind == FileKind::Directory {
                    return LocalUnlinkOutcome::Err(VolumeClientError::IsDir(attr.inode));
                }
                if is_dir {
                    let has_children = entry.local_entries.get(&attr.inode).is_some_and(|m| {
                        m.values().any(|v| matches!(v, LocalDirEntry::Present(_)))
                    });
                    if has_children {
                        return LocalUnlinkOutcome::Err(VolumeClientError::NotEmpty(attr.inode));
                    }
                    entry.nested_dirs.remove(&attr.inode);
                    entry.complete_dirs.remove(&attr.inode);
                    entry.local_entries.remove(&attr.inode);
                }
                unlinked_local_inode = Some(attr.inode);
            }
            None => {
                if parent_is_complete {
                    return LocalUnlinkOutcome::Err(VolumeClientError::NotFound(format!(
                        "{parent}/{name}"
                    )));
                }
            }
        }

        if entry.pending_ops.is_empty() {
            entry.batch_started_at = Some(now);
        }
        entry.pending_ops.push(DirBatchOp::Unlink {
            parent,
            name: name.to_owned(),
            is_dir,
        });
        entry
            .local_entries
            .entry(parent)
            .or_default()
            .insert(name.to_owned(), LocalDirEntry::Tombstone);

        let hit_batch_cap = entry.pending_ops.len() >= max_ops;
        if let Some(ino) = unlinked_local_inode {
            st.unpublished_files.remove(&ino);
            if is_dir {
                st.unpublished_dirs.remove(&ino);
                st.dir_to_root.remove(&ino);
            }
        }

        LocalUnlinkOutcome::Done {
            root_dir,
            unlinked_local_inode,
            hit_batch_cap,
        }
    }

    /// Consult the local directory-lease overlay for `(parent, name)`.
    pub fn lookup_local(&self, parent: InodeId, name: &str) -> LocalLookupResult {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(&root_dir) = st.dir_to_root.get(&parent) else {
            return LocalLookupResult::Miss;
        };
        if let Some(entry) = st.leases.get(&root_dir)
            && let Some(local) = entry.local_entries.get(&parent).and_then(|m| m.get(name))
        {
            return match local {
                LocalDirEntry::Present(attr) => {
                    if attr.kind == FileKind::Directory
                        && entry.stale_dir_attrs.contains(&attr.inode)
                        && !st.unpublished_dirs.contains(&attr.inode)
                    {
                        LocalLookupResult::Miss
                    } else {
                        LocalLookupResult::Hit(attr.clone())
                    }
                }
                LocalDirEntry::Tombstone => LocalLookupResult::Tombstoned,
            };
        }
        if st.unpublished_dirs.contains(&parent)
            || st
                .leases
                .get(&root_dir)
                .is_some_and(|e| e.complete_dirs.contains(&parent))
        {
            LocalLookupResult::UnpublishedParentMiss
        } else {
            LocalLookupResult::Miss
        }
    }

    /// If `dir` is an unpublished or authoritatively tracked locally-created directory under
    /// an active directory lease, return its local entries directly without querying the
    /// volume service.
    pub fn readdir_if_unpublished(&self, dir: InodeId) -> Option<Vec<DirEntry>> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let &root_dir = st.dir_to_root.get(&dir)?;
        let entry = st.leases.get(&root_dir)?;
        if !st.unpublished_dirs.contains(&dir) && !entry.complete_dirs.contains(&dir) {
            return None;
        }
        let mut out = Vec::new();
        if let Some(children) = entry.local_entries.get(&dir) {
            for (name, val) in children {
                if let LocalDirEntry::Present(attr) = val {
                    out.push(DirEntry {
                        name: name.clone(),
                        inode: attr.inode,
                        kind: attr.kind,
                    });
                }
            }
        }
        Some(out)
    }

    /// Merge local directory-lease entries/tombstones on top of service `Readdir` results.
    pub fn merge_readdir(&self, dir: InodeId, remote_entries: Vec<DirEntry>) -> Vec<DirEntry> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(&root_dir) = st.dir_to_root.get(&dir) else {
            return remote_entries;
        };
        let Some(entry) = st.leases.get(&root_dir) else {
            return remote_entries;
        };
        let Some(local) = entry.local_entries.get(&dir) else {
            return remote_entries;
        };

        let mut merged: BTreeMap<String, DirEntry> = remote_entries
            .into_iter()
            .map(|e| (e.name.clone(), e))
            .collect();
        for (name, val) in local {
            match val {
                LocalDirEntry::Present(attr) => {
                    merged.insert(
                        name.clone(),
                        DirEntry {
                            name: name.clone(),
                            inode: attr.inode,
                            kind: attr.kind,
                        },
                    );
                }
                LocalDirEntry::Tombstone => {
                    merged.remove(name);
                }
            }
        }
        merged.into_values().collect()
    }

    /// Update local overlays after a cross-directory or same-directory atomic service `Rename`.
    pub fn record_rename_completed(
        &self,
        old_parent: InodeId,
        old_name: &str,
        new_parent: InodeId,
        new_name: &str,
        moved_attr: &InodeAttr,
    ) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let old_root = st.dir_to_root.get(&old_parent).copied();
        let new_root = st.dir_to_root.get(&new_parent).copied();
        let mut detached_dirs = Vec::new();

        if let Some(old_root) = old_root
            && let Some(entry) = st.leases.get_mut(&old_root)
        {
            if let Some(m) = entry.local_entries.get_mut(&old_parent) {
                m.remove(old_name);
            }
            if moved_attr.kind == FileKind::Directory && new_root != Some(old_root) {
                for dir_ino in entry.detach_dir_subtree(moved_attr.inode) {
                    detached_dirs.push((old_root, dir_ino));
                }
            }
        }

        if let Some(new_root) = new_root
            && let Some(entry) = st.leases.get_mut(&new_root)
        {
            let replaced = entry.local_entries.entry(new_parent).or_default().insert(
                new_name.to_owned(),
                LocalDirEntry::Present(moved_attr.clone()),
            );
            if let Some(LocalDirEntry::Present(prev_attr)) = replaced
                && prev_attr.kind == FileKind::Directory
                && prev_attr.inode != moved_attr.inode
            {
                for dir_ino in entry.detach_dir_subtree(prev_attr.inode) {
                    detached_dirs.push((new_root, dir_ino));
                }
            }
        }

        for (owner_root, dir_ino) in detached_dirs {
            if st.dir_to_root.get(&dir_ino) == Some(&owner_root) {
                st.dir_to_root.remove(&dir_ino);
                st.unpublished_dirs.remove(&dir_ino);
            }
        }
    }

    /// Drain up to `max_batch_ops` pending ops for `root_dir`, returning a [`DrainedDirBatch`]
    /// whose lock is ALREADY RELEASED before the caller uploads blobs or calls `PublishDirBatch`.
    ///
    /// Serializes concurrent flushes targeting the **same** `root_dir` via a per-root
    /// `flushing_roots` flag + `Condvar` (never holding a mutex across RPCs and never
    /// waiting on a second directory while flushing a first).
    pub fn begin_flush_batch(&self, dir_inode: InodeId) -> Option<DrainedDirBatch<'_>> {
        self.begin_flush_batch_limited(dir_inode, self.config.effective_max_batch_ops())
    }

    pub(crate) fn begin_flush_batch_limited(
        &self,
        dir_inode: InodeId,
        max_ops: usize,
    ) -> Option<DrainedDirBatch<'_>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let root_dir = st
            .dir_to_root
            .get(&dir_inode)
            .copied()
            .or_else(|| st.flushing_roots.contains(&dir_inode).then_some(dir_inode))?;

        while st.flushing_roots.contains(&root_dir) {
            st = self.flush_cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }

        let entry = st.leases.get_mut(&root_dir)?;
        if entry.pending_ops.is_empty() {
            return None;
        }

        let take_n = entry.pending_ops.len().min(max_ops);
        let ops: Vec<DirBatchOp> = entry.pending_ops.drain(..take_n).collect();
        let has_more = !entry.pending_ops.is_empty();
        if !has_more {
            entry.batch_started_at = None;
        }
        let epoch = entry.epoch;

        st.flushing_roots.insert(root_dir);
        st.in_flight_flush_ops.insert(root_dir, ops.len());
        drop(st);

        Some(DrainedDirBatch {
            root_dir,
            epoch,
            ops,
            has_more,
            _flush_guard: FlushRootGuard {
                state: &self.state,
                cv: &self.flush_cv,
                root_dir,
            },
        })
    }

    /// Sample the current monotonic batch-flush generation before issuing a `Lookup` or
    /// `Setattr` RPC, and pass it to [`Self::refresh_local_dir_attr`] or
    /// [`Self::refresh_local_attr_by_inode`] so a reply that raced with a concurrent
    /// `complete_flush_batch` cannot clear `stale_dir_attrs` or overwrite the overlay with
    /// pre-batch attributes.
    pub fn current_flush_gen(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .flush_gen
    }

    /// Refresh a published directory's cached overlay `InodeAttr` after an authoritative
    /// `Lookup` or `Setattr` reply from the service, clearing its `stale_dir_attrs` marker
    /// (`#2305`) only if no newer batch completed on this lease after `sampled_flush_gen`.
    pub fn refresh_local_dir_attr(
        &self,
        parent: InodeId,
        name: &str,
        attr: &InodeAttr,
        sampled_flush_gen: u64,
    ) {
        if attr.kind != FileKind::Directory {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(&root_dir) = st.dir_to_root.get(&parent) else {
            return;
        };
        if let Some(entry) = st.leases.get_mut(&root_dir) {
            if entry.flush_gen > sampled_flush_gen {
                return;
            }
            if let Some(LocalDirEntry::Present(existing)) = entry
                .local_entries
                .get_mut(&parent)
                .and_then(|m| m.get_mut(name))
                && existing.inode == attr.inode
            {
                *existing = attr.clone();
            }
            entry.stale_dir_attrs.remove(&attr.inode);
        }
    }

    /// Update any cached overlay `InodeAttr` matching `attr.inode` after an authoritative
    /// `Setattr` reply, clearing its `stale_dir_attrs` marker (`#2305`) only if no newer
    /// batch completed on this lease after `sampled_flush_gen`.
    pub fn refresh_local_attr_by_inode(&self, attr: &InodeAttr, sampled_flush_gen: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(&root_dir) = st.dir_to_root.get(&attr.parent) else {
            return;
        };
        if let Some(entry) = st.leases.get_mut(&root_dir) {
            if entry.flush_gen > sampled_flush_gen {
                return;
            }
            if let Some(children) = entry.local_entries.get_mut(&attr.parent) {
                for val in children.values_mut() {
                    if let LocalDirEntry::Present(existing) = val
                        && existing.inode == attr.inode
                    {
                        *existing = attr.clone();
                        break;
                    }
                }
            }
            if attr.kind == FileKind::Directory {
                entry.stale_dir_attrs.remove(&attr.inode);
            }
        }
    }

    /// Record that `flushed_ops` were committed by `PublishDirBatch`, clearing unpublished
    /// markers for those files and nested directories and marking every directory whose
    /// entries were mutated in the batch as needing an authoritative attr refresh (`#2305`).
    ///
    /// Returns the list of affected parent directory inodes so the caller can also evict
    /// stale cached directory attributes from the inode cache.
    pub fn complete_flush_batch(
        &self,
        root_dir: InodeId,
        flushed_ops: &[DirBatchOp],
    ) -> Vec<InodeId> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.in_flight_flush_ops.remove(&root_dir);
        let mut affected_dirs = HashSet::new();
        for op in flushed_ops {
            match op {
                DirBatchOp::CreateFile { parent, inode, .. }
                | DirBatchOp::Symlink { parent, inode, .. } => {
                    st.unpublished_files.remove(inode);
                    affected_dirs.insert(*parent);
                }
                DirBatchOp::Mkdir { parent, inode, .. } => {
                    st.unpublished_dirs.remove(inode);
                    affected_dirs.insert(*parent);
                }
                DirBatchOp::Unlink { parent, .. } => {
                    affected_dirs.insert(*parent);
                }
                DirBatchOp::Setattr { inode, .. } => {
                    affected_dirs.insert(*inode);
                }
            }
        }
        if st.leases.contains_key(&root_dir) {
            st.flush_gen = st.flush_gen.saturating_add(1);
            let flush_gen = st.flush_gen;
            if let Some(entry) = st.leases.get_mut(&root_dir) {
                entry.flush_gen = flush_gen;
                for &dir_ino in &affected_dirs {
                    entry.stale_dir_attrs.insert(dir_ino);
                }
            }
        }
        affected_dirs.into_iter().collect()
    }

    /// Re-queue `ops` at the front of `root_dir`'s pending queue if a flush failed transiently.
    pub fn restore_failed_batch(&self, root_dir: InodeId, mut ops: Vec<DirBatchOp>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.in_flight_flush_ops.remove(&root_dir);
        if let Some(entry) = st.leases.get_mut(&root_dir) {
            ops.append(&mut entry.pending_ops);
            entry.pending_ops = ops;
            if entry.batch_started_at.is_none() {
                entry.batch_started_at = Some(Instant::now());
            }
        } else {
            Self::record_discarded(&mut st, root_dir, ops.len());
        }
    }

    /// Remove a directory lease (after release or revocation) and return all file inodes
    /// that were still marked unpublished under it.
    pub fn remove_lease(&self, root_dir: InodeId) -> Vec<InodeId> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::remove_lease_locked(&mut st, root_dir)
    }

    /// Remove a directory lease if its currently held epoch is at most `epoch`, returning
    /// all file inodes that were still marked unpublished under it.
    pub fn remove_lease_if_epoch(&self, root_dir: InodeId, epoch: DirLeaseEpoch) -> Vec<InodeId> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.leases.get(&root_dir).is_some_and(|e| e.epoch <= epoch) {
            return Vec::new();
        }
        Self::remove_lease_locked(&mut st, root_dir)
    }

    fn remove_lease_locked(st: &mut DirLeaseState, root_dir: InodeId) -> Vec<InodeId> {
        if let Some(entry) = st.leases.remove(&root_dir) {
            if !entry.pending_ops.is_empty() {
                Self::record_discarded(st, root_dir, entry.pending_ops.len());
            }
            st.dir_to_root.remove(&root_dir);
            for nested in entry.nested_dirs {
                st.dir_to_root.remove(&nested);
                st.unpublished_dirs.remove(&nested);
            }
        }
        let mut removed_files = Vec::new();
        st.unpublished_files.retain(|&ino, &mut root| {
            if root == root_dir {
                removed_files.push(ino);
                false
            } else {
                true
            }
        });
        removed_files
    }

    /// Return deduplicated, canonically sorted root leased directories covering `dirs`.
    pub fn affected_roots_sorted(&self, dirs: &[InodeId]) -> Vec<InodeId> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut roots: Vec<InodeId> = dirs
            .iter()
            .filter_map(|d| st.dir_to_root.get(d).copied())
            .collect();
        roots.sort_unstable();
        roots.dedup();
        roots
    }

    /// Export all active directory leases for snapshot/resume serialization.
    pub fn export_snapshot(&self) -> Vec<SnapshotDirLease> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<SnapshotDirLease> = st
            .leases
            .values()
            .map(|e| {
                let mut nested: Vec<InodeId> = e.nested_dirs.iter().copied().collect();
                nested.sort_unstable();
                SnapshotDirLease {
                    root_dir: e.root_dir,
                    epoch: e.epoch,
                    ownership: e.ownership,
                    next_ino: e.next_ino,
                    ino_end: e.ino_end,
                    nested_dirs: nested,
                    pending_ops: e.pending_ops.clone(),
                }
            })
            .collect();
        out.sort_by_key(|s| s.root_dir);
        out
    }

    /// Restore active directory leases on `restore_resume` (filtering out any revoked epochs).
    pub fn restore_from_snapshot(
        &self,
        leases: &[SnapshotDirLease],
        revoked_dirs: &HashSet<InodeId>,
    ) -> Result<(), VolumeClientError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        for snap in leases {
            if revoked_dirs.contains(&snap.root_dir) {
                if !snap.pending_ops.is_empty() {
                    Self::record_discarded(&mut st, snap.root_dir, snap.pending_ops.len());
                }
                continue;
            }
            let mut local_entries: HashMap<InodeId, BTreeMap<String, LocalDirEntry>> =
                HashMap::new();
            let mut nested_set: HashSet<InodeId> = snap.nested_dirs.iter().copied().collect();
            let mut complete_dirs: HashSet<InodeId> = HashSet::new();

            for op in &snap.pending_ops {
                match op {
                    DirBatchOp::CreateFile {
                        parent,
                        inode,
                        name,
                        mode,
                        uid,
                        gid,
                        size,
                        mtime_unix_ms,
                        ..
                    } => {
                        let (uid, gid) = snap.ownership.map_to_canonical(*uid, *gid)?;
                        local_entries.entry(*parent).or_default().insert(
                            name.clone(),
                            LocalDirEntry::Present(InodeAttr {
                                symlink_target: None,
                                inode: *inode,
                                parent: *parent,
                                kind: FileKind::Regular,
                                mode: *mode,
                                uid,
                                gid,
                                size: *size,
                                mtime_unix_ms: *mtime_unix_ms,
                                atime_unix_ms: *mtime_unix_ms,
                                nlink: 1,
                            }),
                        );
                        st.unpublished_files.insert(*inode, snap.root_dir);
                    }
                    DirBatchOp::Mkdir {
                        parent,
                        inode,
                        name,
                        mode,
                        uid,
                        gid,
                        mtime_unix_ms,
                    } => {
                        let (uid, gid) = snap.ownership.map_to_canonical(*uid, *gid)?;
                        local_entries.entry(*parent).or_default().insert(
                            name.clone(),
                            LocalDirEntry::Present(InodeAttr {
                                symlink_target: None,
                                inode: *inode,
                                parent: *parent,
                                kind: FileKind::Directory,
                                mode: *mode,
                                uid,
                                gid,
                                size: 0,
                                mtime_unix_ms: *mtime_unix_ms,
                                atime_unix_ms: *mtime_unix_ms,
                                nlink: 2,
                            }),
                        );
                        local_entries.entry(*inode).or_default();
                        nested_set.insert(*inode);
                        complete_dirs.insert(*inode);
                        st.unpublished_dirs.insert(*inode);
                    }
                    DirBatchOp::Symlink {
                        parent,
                        inode,
                        name,
                        target,
                        mode,
                        uid,
                        gid,
                        mtime_unix_ms,
                    } => {
                        if !crate::proto::valid_symlink_target(target) {
                            return Err(crate::VolumeClientError::Wire(
                                rvisor_protocol::WireError::InvalidField("invalid symlink target"),
                            ));
                        }
                        let (uid, gid) = snap.ownership.map_to_canonical(*uid, *gid)?;
                        local_entries.entry(*parent).or_default().insert(
                            name.clone(),
                            LocalDirEntry::Present(InodeAttr {
                                symlink_target: Some(target.clone()),
                                inode: *inode,
                                parent: *parent,
                                kind: FileKind::Symlink,
                                mode: *mode,
                                uid,
                                gid,
                                size: target.len() as u64,
                                mtime_unix_ms: *mtime_unix_ms,
                                atime_unix_ms: *mtime_unix_ms,
                                nlink: 1,
                            }),
                        );
                        st.unpublished_files.insert(*inode, snap.root_dir);
                    }
                    DirBatchOp::Unlink { parent, name, .. } => {
                        local_entries
                            .entry(*parent)
                            .or_default()
                            .insert(name.clone(), LocalDirEntry::Tombstone);
                    }
                    DirBatchOp::Setattr { .. } => {}
                }
            }

            st.dir_to_root.insert(snap.root_dir, snap.root_dir);
            for &nested in &nested_set {
                st.dir_to_root.insert(nested, snap.root_dir);
            }

            st.leases.insert(
                snap.root_dir,
                DirLeaseEntry {
                    root_dir: snap.root_dir,
                    epoch: snap.epoch,
                    ownership: snap.ownership,
                    next_ino: snap.next_ino,
                    ino_end: snap.ino_end,
                    nested_dirs: nested_set,
                    complete_dirs,
                    pending_ops: snap.pending_ops.clone(),
                    batch_started_at: if snap.pending_ops.is_empty() {
                        None
                    } else {
                        Some(now)
                    },
                    local_entries,
                    stale_dir_attrs: HashSet::new(),
                    flush_gen: 0,
                    draining: 0,
                },
            );
        }
        Ok(())
    }
}

fn format_discarded_dir_ops_error(ops: usize, roots: &[InodeId]) -> Option<VolumeClientError> {
    if ops == 0 {
        return None;
    }
    Some(VolumeClientError::InconsistentState(format!(
        "discarded {ops} unpublished batched directory op(s) on dir inode(s) {roots:?} after directory lease loss"
    )))
}

fn validate_entry_name(name: &str) -> Result<(), VolumeClientError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(VolumeClientError::InvalidArgument(format!(
            "invalid directory entry name: {name:?}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_flush_gen_does_not_clear_stale_dir_attrs_or_overwrite_entry() {
        let mgr = DirLeaseManager::new(DirLeaseConfig::default());
        mgr.install_lease(1, 1, 100, 64, OwnershipMap::Passthrough);

        let sub_attr = match mgr.try_mkdir_local(1, "sub", 0o755, 0, 0, 1000) {
            LocalMutationOutcome::Done { attr, .. } => attr,
            other => panic!("expected Done for sub mkdir, got {other:?}"),
        };
        assert_eq!(sub_attr.nlink, 2);

        let _ = mgr.try_mkdir_local(sub_attr.inode, "child1", 0o755, 0, 0, 1001);
        let batch1 = mgr.begin_flush_batch(1).expect("batch 1");
        let ops1 = batch1.ops.clone();
        drop(batch1);
        mgr.complete_flush_batch(1, &ops1);

        // After batch 1 completes, `sub` is marked stale and lookup_local misses.
        assert_eq!(mgr.lookup_local(1, "sub"), LocalLookupResult::Miss);
        let sampled_before_batch2 = mgr.current_flush_gen();

        // Simulate a second batch completing while a Lookup / Setattr RPC was in flight.
        let _ = mgr.try_mkdir_local(sub_attr.inode, "child2", 0o755, 0, 0, 1002);
        let batch2 = mgr.begin_flush_batch(1).expect("batch 2");
        let ops2 = batch2.ops.clone();
        drop(batch2);
        mgr.complete_flush_batch(1, &ops2);
        assert!(mgr.current_flush_gen() > sampled_before_batch2);

        let mut pre_batch2_attr = sub_attr.clone();
        pre_batch2_attr.nlink = 3;
        pre_batch2_attr.mtime_unix_ms = 1001;

        // Refreshing with the older sampled_flush_gen MUST NOT clear stale_dir_attrs or overwrite.
        mgr.refresh_local_dir_attr(1, "sub", &pre_batch2_attr, sampled_before_batch2);
        assert_eq!(mgr.lookup_local(1, "sub"), LocalLookupResult::Miss);
        {
            let st = mgr.state.lock().unwrap();
            let entry = st.leases.get(&1).unwrap();
            assert!(entry.stale_dir_attrs.contains(&sub_attr.inode));
            assert_eq!(
                entry.local_entries[&1].get("sub"),
                Some(&LocalDirEntry::Present(sub_attr.clone()))
            );
        }

        mgr.refresh_local_attr_by_inode(&pre_batch2_attr, sampled_before_batch2);
        assert_eq!(mgr.lookup_local(1, "sub"), LocalLookupResult::Miss);
        {
            let st = mgr.state.lock().unwrap();
            let entry = st.leases.get(&1).unwrap();
            assert!(entry.stale_dir_attrs.contains(&sub_attr.inode));
            assert_eq!(
                entry.local_entries[&1].get("sub"),
                Some(&LocalDirEntry::Present(sub_attr.clone()))
            );
        }

        // Refreshing with the current flush_gen succeeds and clears stale_dir_attrs.
        let fresh_gen = mgr.current_flush_gen();
        let mut post_batch2_attr = sub_attr.clone();
        post_batch2_attr.nlink = 4;
        post_batch2_attr.mtime_unix_ms = 1002;
        mgr.refresh_local_dir_attr(1, "sub", &post_batch2_attr, fresh_gen);
        assert_eq!(
            mgr.lookup_local(1, "sub"),
            LocalLookupResult::Hit(post_batch2_attr.clone())
        );

        // And a subsequent batch + fresh refresh via refresh_local_attr_by_inode also works.
        let _ = mgr.try_mkdir_local(sub_attr.inode, "child3", 0o755, 0, 0, 1003);
        let batch3 = mgr.begin_flush_batch(1).expect("batch 3");
        let ops3 = batch3.ops.clone();
        drop(batch3);
        mgr.complete_flush_batch(1, &ops3);
        assert_eq!(mgr.lookup_local(1, "sub"), LocalLookupResult::Miss);

        let gen3 = mgr.current_flush_gen();
        let mut post_batch3_attr = post_batch2_attr;
        post_batch3_attr.nlink = 5;
        post_batch3_attr.mtime_unix_ms = 1003;
        mgr.refresh_local_attr_by_inode(&post_batch3_attr, gen3);
        assert_eq!(
            mgr.lookup_local(1, "sub"),
            LocalLookupResult::Hit(post_batch3_attr)
        );
    }
}
