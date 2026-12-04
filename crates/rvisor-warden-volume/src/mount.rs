//! Close-to-open shared volume mount (`SharedVolumeMount`).
//!
//! Coordinates [`VolumeSession`], [`VolumeCacheState`], [`LocalLockTable`], [`DirLeaseManager`],
//! recall-with-progress handling, writable shared mapping gating, and clone/resume snapshot
//! export and restore — all under `#![forbid(unsafe_code)]` with zero locks held across any
//! [`VolumeTransport`], [`BlobUploader`], or [`BlobReader`] call.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::sync::{Condvar, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rvisor_protocol::{JobId, PlacementEpoch};

use crate::cache::{
    ActiveFileLease, CommittedExtent, DirtyPage, DirtyPageSnapshot, InodeCacheEntry,
    MAX_EXTENT_UPLOAD_BYTES, PAGE_SIZE, VolumeCacheState,
};
use crate::dir_lease::{
    DirLeaseConfig, DirLeaseManager, LocalLookupResult, LocalMutationOutcome, LocalUnlinkOutcome,
    NewEntry,
};
use crate::error::VolumeClientError;
use crate::proto::{
    BlobSlice, ByteRangeLock, DirBatchOp, DirEntry, DirLeaseEpoch, EXTENT_ALIGN, Extent,
    ExtentBacking, ExtentDelta, ExtentVersion, FileKind, HeldLease, InodeAttr, InodeId, LeaseEpoch,
    LeaseMode, LockKind, LockOwner, LockResult, OpenFlags, OpenHandle, RecallNotice,
    VolumeFsyncMode, VolumeId, VolumeRequest, VolumeResponse,
};
use crate::recall::{
    DEFAULT_RECALL_CHUNK_BYTES, DirRecallOutcome, FileRecallOutcome, RecallOutcome,
    SharedMmapRecallPolicy,
};
use crate::session::{
    DEFAULT_MAX_RECONNECT_RETRIES, ReconnectOutcome, ReplayedAcquireTarget, SessionInfo,
    VolumeSession,
};
use crate::snapshot::{
    SnapshotDirtyExtent, SnapshotDirtyInode, SnapshotFileLease, SnapshotInodeLocks,
    SnapshotOpenHandle, VOLUME_SNAPSHOT_VERSION, VolumeMountSnapshot,
};
use crate::transport::{BlobReader, BlobUploader, VolumeTransport};

/// Default maximum number of client-side sub-page rebase retries on `ExtentVersionConflict`
/// under [`ExtentConflictPolicy::RebaseSubPage`].
pub const DEFAULT_MAX_CONFLICT_REBASE_RETRIES: usize = 16;

/// Default maximum consecutive failed attempts for a deferred recall notice before the mount
/// gives up the lease as revoked and drops the notice.
///
/// At the warden's 25 ms recall poll interval, 400 attempts spans at least 10 seconds — twice
/// the volume service's default 5-second recall deadline (`recall_silence_ms`).
pub const DEFAULT_RECALL_RETRY_LIMIT: u32 = 400;

/// Policy governing concurrent writes inside the same 4 KiB extent when another sandbox
/// advances the extent's version between local write and `Publish` (`B:F14.4`).
///
/// Clone-inherited and post-revocation dirty pages (`strict_version_check == true`)
/// ALWAYS enforce strict base-version checks and fail closed with
/// [`VolumeClientError::ExtentVersionConflict`] regardless of this policy (`A:F9.4`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum ExtentConflictPolicy {
    /// Omit `expected_base_versions` on live non-strict publishes so the latest publisher's
    /// 4 KiB page buffer overwrites the server extent (may clobber disjoint concurrent writes
    /// inside the same 4 KiB page).
    LastPublishWins,
    /// Send `expected_base_versions` and fail closed immediately with
    /// [`VolumeClientError::ExtentVersionConflict`] when any extent version advanced.
    FailClosed,
    /// Send `expected_base_versions`; when a live non-strict dirty page conflicts on `Publish`,
    /// fetch the server's latest extent bytes, re-apply ONLY this client's recorded local byte
    /// ranges (`dirty_ranges`) on top of the fresh page, and retry `Publish` up to
    /// `max_conflict_rebase_retries` times.
    #[default]
    RebaseSubPage,
}

/// Configuration for mounting a shared volume via [`SharedVolumeMount`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MountConfig {
    pub volume_id: VolumeId,
    pub job_id: JobId,
    pub placement_epoch: PlacementEpoch,
    pub fsync_mode: VolumeFsyncMode,
    pub dir_lease: DirLeaseConfig,
    /// Maximum dirty bytes uploaded and published per chunk during a recall before emitting
    /// a `ReportRecallProgress` heartbeat.
    pub recall_chunk_bytes: usize,
    /// How to handle an active writable shared mapping when its exclusive lease is recalled.
    pub shared_mmap_recall_policy: SharedMmapRecallPolicy,
    /// How to resolve stale 4 KiB extent base versions on live `Publish` (`B:F14.4`).
    /// Clone-inherited and post-revocation dirty pages ALWAYS fail closed (`A:F9.4`).
    pub extent_conflict_policy: ExtentConflictPolicy,
    /// Maximum client-side rebase retry attempts per chunk under
    /// [`ExtentConflictPolicy::RebaseSubPage`].
    pub max_conflict_rebase_retries: usize,
    /// Automatic reconnect retry budget for transient disconnects during RPCs.
    pub max_reconnect_retries: usize,
    /// Maximum consecutive failed recall attempts per `(target, epoch)` notice before giving
    /// up the lease as revoked and dropping the notice.
    ///
    /// At the warden's 25 ms poll interval, the default of 400 attempts is at least ten
    /// seconds, twice the service's default recall deadline.
    pub recall_retry_limit: u32,
}

impl MountConfig {
    /// Construct a default mount configuration for `(volume_id, job_id, placement_epoch)`.
    pub fn new(volume_id: VolumeId, job_id: JobId, placement_epoch: PlacementEpoch) -> Self {
        Self {
            volume_id,
            job_id,
            placement_epoch,
            fsync_mode: VolumeFsyncMode::RemoteDurable,
            dir_lease: DirLeaseConfig::default(),
            recall_chunk_bytes: DEFAULT_RECALL_CHUNK_BYTES,
            shared_mmap_recall_policy: SharedMmapRecallPolicy::RevokeAfterPublish,
            extent_conflict_policy: ExtentConflictPolicy::RebaseSubPage,
            max_conflict_rebase_retries: DEFAULT_MAX_CONFLICT_REBASE_RETRIES,
            max_reconnect_retries: DEFAULT_MAX_RECONNECT_RETRIES,
            recall_retry_limit: DEFAULT_RECALL_RETRY_LIMIT,
        }
    }

    pub const fn with_fsync_mode(mut self, mode: VolumeFsyncMode) -> Self {
        self.fsync_mode = mode;
        self
    }

    pub const fn with_dir_lease_config(mut self, dir_lease: DirLeaseConfig) -> Self {
        self.dir_lease = dir_lease;
        self
    }

    pub const fn with_recall_chunk_bytes(mut self, bytes: usize) -> Self {
        self.recall_chunk_bytes = bytes;
        self
    }

    pub const fn with_shared_mmap_recall_policy(mut self, policy: SharedMmapRecallPolicy) -> Self {
        self.shared_mmap_recall_policy = policy;
        self
    }

    pub const fn with_extent_conflict_policy(mut self, policy: ExtentConflictPolicy) -> Self {
        self.extent_conflict_policy = policy;
        self
    }

    pub const fn with_max_conflict_rebase_retries(mut self, retries: usize) -> Self {
        self.max_conflict_rebase_retries = retries;
        self
    }

    /// Convenience helper mapping `true` to [`ExtentConflictPolicy::FailClosed`] and `false` to
    /// [`ExtentConflictPolicy::LastPublishWins`].
    pub const fn with_strict_extent_versions(mut self, strict: bool) -> Self {
        self.extent_conflict_policy = if strict {
            ExtentConflictPolicy::FailClosed
        } else {
            ExtentConflictPolicy::LastPublishWins
        };
        self
    }

    pub const fn with_max_reconnect_retries(mut self, retries: usize) -> Self {
        self.max_reconnect_retries = retries;
        self
    }

    pub const fn with_recall_retry_limit(mut self, limit: u32) -> Self {
        self.recall_retry_limit = limit;
        self
    }
}

/// Statistics returned from an internal publish operation.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
struct PublishStats {
    chunks_published: usize,
    bytes_published: u64,
    progress_reports_sent: usize,
}

/// Uploaded dirty pages belonging to one newly created file inside a directory batch.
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

/// One coalesced [`ExtentDelta`] produced by `upload_dirty_snapshots`, paired with the
/// contiguous slice range of constituent [`DirtyPageSnapshot`]s.
struct UploadedExtentRun {
    delta: ExtentDelta,
    snap_range: Range<usize>,
}

fn build_committed_extents(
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

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
enum LeaseTarget {
    File(InodeId),
    Dir(InodeId),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
enum PendingRelease {
    File {
        inode: InodeId,
        epoch: LeaseEpoch,
    },
    Dir {
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
    },
}

impl PendingRelease {
    const fn target(self) -> LeaseTarget {
        match self {
            Self::File { inode, .. } => LeaseTarget::File(inode),
            Self::Dir { dir_inode, .. } => LeaseTarget::Dir(dir_inode),
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum ReleaseOutcome {
    Released,
    StaleEpoch,
}

#[derive(Default)]
struct LeaseRecallState {
    in_flight_acquires: HashMap<LeaseTarget, usize>,
    active_recalls: HashSet<LeaseTarget>,
    waiting_recalls: HashSet<LeaseTarget>,
    pending_releases: BTreeSet<PendingRelease>,
    deferred_recalls: Vec<RecallNotice>,
    recall_failures: HashMap<PendingRelease, u32>,
    possible_orphans: HashMap<LeaseTarget, u64>,
    next_orphan_seq: u64,
}

fn recall_notice_key(notice: &RecallNotice) -> PendingRelease {
    match *notice {
        RecallNotice::FileRecall { inode, epoch, .. } => PendingRelease::File { inode, epoch },
        RecallNotice::DirRecall {
            dir_inode, epoch, ..
        } => PendingRelease::Dir { dir_inode, epoch },
    }
}

fn pending_recall_err(target: LeaseTarget, holder_job_id: JobId) -> VolumeClientError {
    match target {
        LeaseTarget::File(inode) => VolumeClientError::LeasePendingRecall {
            inode,
            holder_job_id,
        },
        LeaseTarget::Dir(dir_inode) => VolumeClientError::DirLeasePendingRecall {
            dir_inode,
            holder_job_id,
        },
    }
}

impl LeaseRecallState {
    /// Returns `true` if any in-flight acquire conflicts with `target`.
    ///
    /// File targets match by exact inode; directory targets treat ANY directory acquire as
    /// conflicting with ANY directory recall because an ancestor directory lease covers
    /// nested directories whose mapping may already be cleared or untracked.
    fn has_conflicting_in_flight_acquire(&self, target: LeaseTarget) -> bool {
        match target {
            LeaseTarget::File(_) => self.in_flight_acquires.contains_key(&target),
            LeaseTarget::Dir(_) => self
                .in_flight_acquires
                .keys()
                .any(|t| matches!(t, LeaseTarget::Dir(_))),
        }
    }

    /// Returns `true` if any active recall conflicts with `target` (same rule as
    /// [`Self::has_conflicting_in_flight_acquire`]).
    fn has_conflicting_active_recall(&self, target: LeaseTarget) -> bool {
        match target {
            LeaseTarget::File(_) => self.active_recalls.contains(&target),
            LeaseTarget::Dir(_) => self
                .active_recalls
                .iter()
                .any(|t| matches!(t, LeaseTarget::Dir(_))),
        }
    }

    /// Returns `true` if any waiting recall conflicts with `target` (same rule as
    /// [`Self::has_conflicting_in_flight_acquire`]).
    fn has_conflicting_waiting_recall(&self, target: LeaseTarget) -> bool {
        match target {
            LeaseTarget::File(_) => self.waiting_recalls.contains(&target),
            LeaseTarget::Dir(_) => self
                .waiting_recalls
                .iter()
                .any(|t| matches!(t, LeaseTarget::Dir(_))),
        }
    }

    fn push_deferred_recall(&mut self, notice: RecallNotice) {
        let key = recall_notice_key(&notice);
        if !self
            .deferred_recalls
            .iter()
            .any(|existing| recall_notice_key(existing) == key)
        {
            self.deferred_recalls.push(notice);
        }
    }
}

/// RAII guard recording an in-flight lease acquire target until the granted lease is
/// installed locally (or acquisition ends).
struct InFlightAcquireGuard<'a> {
    state: &'a Mutex<LeaseRecallState>,
    target: LeaseTarget,
}

impl<'a> InFlightAcquireGuard<'a> {
    fn try_enter(
        state: &'a Mutex<LeaseRecallState>,
        target: LeaseTarget,
        job_id: JobId,
    ) -> Result<Self, VolumeClientError> {
        let mut rs = state.lock().unwrap_or_else(|e| e.into_inner());
        if rs.has_conflicting_active_recall(target) || rs.has_conflicting_waiting_recall(target) {
            return Err(pending_recall_err(target, job_id));
        }
        *rs.in_flight_acquires.entry(target).or_insert(0) += 1;
        Ok(Self { state, target })
    }
}

impl Drop for InFlightAcquireGuard<'_> {
    fn drop(&mut self) {
        let mut rs = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = rs.in_flight_acquires.get_mut(&self.target) {
            *count -= 1;
            if *count == 0 {
                rs.in_flight_acquires.remove(&self.target);
            }
        }
    }
}

/// RAII guard recording an active recall on `target` until the recall handler (and any
/// retry-limit give-up release) finishes or unwinds.
struct ActiveRecallGuard<'a> {
    state: &'a Mutex<LeaseRecallState>,
    done_cv: &'a Condvar,
    target: LeaseTarget,
}

impl<'a> ActiveRecallGuard<'a> {
    fn try_enter(
        state: &'a Mutex<LeaseRecallState>,
        done_cv: &'a Condvar,
        target: LeaseTarget,
        job_id: JobId,
    ) -> Result<Self, VolumeClientError> {
        let mut rs = state.lock().unwrap_or_else(|e| e.into_inner());
        if rs.has_conflicting_in_flight_acquire(target) || rs.has_conflicting_active_recall(target)
        {
            return Err(pending_recall_err(target, job_id));
        }
        rs.active_recalls.insert(target);
        Ok(Self {
            state,
            done_cv,
            target,
        })
    }

    fn try_enter_or_defer(
        state: &'a Mutex<LeaseRecallState>,
        done_cv: &'a Condvar,
        target: LeaseTarget,
        notice: RecallNotice,
    ) -> Option<Self> {
        let mut rs = state.lock().unwrap_or_else(|e| e.into_inner());
        let blocked_by_acquire = rs.has_conflicting_in_flight_acquire(target);
        if blocked_by_acquire || rs.has_conflicting_active_recall(target) {
            if blocked_by_acquire {
                rs.waiting_recalls.insert(target);
            }
            rs.push_deferred_recall(notice);
            return None;
        }
        rs.waiting_recalls.remove(&target);
        rs.active_recalls.insert(target);
        Some(Self {
            state,
            done_cv,
            target,
        })
    }
}

impl Drop for ActiveRecallGuard<'_> {
    fn drop(&mut self) {
        let mut rs = self.state.lock().unwrap_or_else(|e| e.into_inner());
        rs.active_recalls.remove(&self.target);
        drop(rs);
        self.done_cv.notify_all();
    }
}

/// Warden client mount for a shared volume implementing close-to-open caching, local
/// exclusive-lease writes and locks, writable shared mapping gating, directory lease
/// batching, chunked recall with progress, session reconnect, and clone/resume snapshots.
pub struct SharedVolumeMount<T: VolumeTransport, U: BlobUploader, R: BlobReader> {
    config: MountConfig,
    session: VolumeSession<T>,
    uploader: U,
    reader: R,
    cache: Mutex<VolumeCacheState>,
    #[cfg(test)]
    pub(crate) before_cache_insert: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    dir_leases: DirLeaseManager,
    recall_state: Mutex<LeaseRecallState>,
    recall_done_cv: Condvar,
}

impl<T: VolumeTransport, U: BlobUploader, R: BlobReader> SharedVolumeMount<T, U, R> {
    /// Mount a shared volume by opening a fresh metadata session with the service.
    pub fn mount(
        config: MountConfig,
        transport: T,
        uploader: U,
        reader: R,
    ) -> Result<Self, VolumeClientError> {
        let (session, _revoked) = VolumeSession::open_with_retries(
            config.volume_id,
            config.job_id,
            config.placement_epoch,
            Vec::new(),
            transport,
            config.max_reconnect_retries,
        )?;
        Ok(Self {
            dir_leases: DirLeaseManager::new(config.dir_lease),
            config,
            session,
            uploader,
            reader,
            cache: Mutex::new(VolumeCacheState::new()),
            #[cfg(test)]
            before_cache_insert: Mutex::new(None),
            recall_state: Mutex::new(LeaseRecallState::default()),
            recall_done_cv: Condvar::new(),
        })
    }

    /// Return the mount's immutable configuration.
    pub const fn config(&self) -> MountConfig {
        self.config
    }

    /// Return a reference to the underlying [`VolumeSession`].
    pub const fn session(&self) -> &VolumeSession<T> {
        &self.session
    }

    /// Snapshot current session identity, placement epoch, and sequence counter.
    pub fn session_info(&self) -> SessionInfo {
        self.session.info()
    }

    /// Reconnect the underlying session at `new_epoch` (e.g. after live move, relay restart,
    /// or leader failover), re-presenting held leases and replaying unacknowledged calls.
    pub fn reconnect(
        &self,
        new_epoch: PlacementEpoch,
    ) -> Result<ReconnectOutcome, VolumeClientError> {
        let observed_seq = self.orphan_seq();
        let (outcome, granted_acquires) =
            self.session
                .reconnect_with_acquire_outcomes(new_epoch, |target| match target {
                    ReplayedAcquireTarget::File(inode) => {
                        self.record_possible_orphan(LeaseTarget::File(inode));
                    }
                    ReplayedAcquireTarget::Dir(dir_inode) => {
                        self.record_possible_orphan(LeaseTarget::Dir(dir_inode));
                    }
                })?;
        // `OpenSession` validates only the leases re-presented by the client and never revokes or
        // reports omitted leases (or newer epochs), so `possible_orphans` must stay intact here.
        self.apply_revoked_leases(&outcome.revoked_leases);
        for target in granted_acquires {
            match target {
                ReplayedAcquireTarget::File(inode) => {
                    self.clear_possible_orphan_on_acquire(LeaseTarget::File(inode), observed_seq);
                }
                ReplayedAcquireTarget::Dir(dir_inode) => {
                    self.clear_possible_orphan_on_acquire(
                        LeaseTarget::Dir(dir_inode),
                        observed_seq,
                    );
                }
            }
        }
        Ok(outcome)
    }

    /// Announce a planned pause until `until_unix_ms` so recall silence timers excuse the pause.
    pub fn announce_pause(&self, until_unix_ms: u64) -> Result<(), VolumeClientError> {
        let res = self.session.announce_pause(until_unix_ms);
        self.reconcile_session_revocations();
        res
    }

    // -----------------------------------------------------------------------
    // Inspection helpers
    // -----------------------------------------------------------------------

    /// Active `(LeaseMode, LeaseEpoch)` currently held on `inode`, if any.
    pub fn file_lease(&self, inode: InodeId) -> Option<(LeaseMode, LeaseEpoch)> {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .inodes
            .get(&inode)
            .and_then(|e| e.lease)
            .map(|l| (l.mode, l.epoch))
    }

    /// Active directory lease epoch covering `dir_inode`, if any.
    pub fn dir_lease(&self, dir_inode: InodeId) -> Option<DirLeaseEpoch> {
        self.dir_leases.lease_epoch_for_dir(dir_inode)
    }

    /// Pending batched directory mutations queued under `dir_inode`.
    pub fn pending_dir_ops(&self, dir_inode: InodeId) -> usize {
        self.dir_leases.pending_op_count(dir_inode)
    }

    /// Returns `true` if `inode` was created locally under an active directory lease and
    /// has not yet been published to the volume service.
    pub fn is_unpublished_dir_file(&self, inode: InodeId) -> bool {
        self.dir_leases.unpublished_file_root(inode).is_some()
    }

    /// Returns `true` if `inode`'s lease was marked revoked (e.g. after a `StaleLeaseEpoch`).
    pub fn is_lease_revoked(&self, inode: InodeId) -> bool {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.inodes.get(&inode).is_some_and(|e| e.lease_revoked)
    }

    /// Returns `true` if `inode` currently has an active writable shared mapping.
    pub fn has_writable_shared_mmap(&self, inode: InodeId) -> bool {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .inodes
            .get(&inode)
            .is_some_and(|e| e.writable_shared_mmaps > 0)
    }

    /// Returns `true` if a writable shared mapping on `inode` was revoked during a recall.
    pub fn was_shared_mmap_revoked(&self, inode: InodeId) -> bool {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .inodes
            .get(&inode)
            .is_some_and(|e| e.shared_mmap_revoked)
    }

    /// Total unpublished local dirty bytes buffered for `inode`.
    pub fn dirty_bytes(&self, inode: InodeId) -> u64 {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .inodes
            .get(&inode)
            .map_or(0, InodeCacheEntry::dirty_bytes)
    }

    /// Returns `true` if `inode` has unpublished local dirty pages or an unpublished local size.
    pub fn has_unpublished_state(&self, inode: InodeId) -> bool {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .inodes
            .get(&inode)
            .is_some_and(InodeCacheEntry::has_unpublished_state)
    }

    /// Returns `true` if `inode` is live (not unlinked) and has unpublished local dirty pages or
    /// an unpublished local size.
    pub fn needs_publish(&self, inode: InodeId) -> bool {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .inodes
            .get(&inode)
            .is_some_and(InodeCacheEntry::needs_publish)
    }

    /// Active local advisory locks currently held under an exclusive lease for `inode`.
    pub fn local_locks(&self, inode: InodeId) -> Vec<ByteRangeLock> {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .inodes
            .get(&inode)
            .map(|e| e.local_locks.export_locks())
            .unwrap_or_default()
    }

    /// Returns `(in_flight_acquires, active_recalls, waiting_recalls, deferred_recalls, pending_releases)`
    /// counts for integration-test invariant checks.
    #[doc(hidden)]
    pub fn debug_recall_state_counts(&self) -> (usize, usize, usize, usize, usize) {
        let rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
        (
            rs.in_flight_acquires.len(),
            rs.active_recalls.len(),
            rs.waiting_recalls.len(),
            rs.deferred_recalls.len(),
            rs.pending_releases.len(),
        )
    }

    /// Returns `true` if any cached file lease is currently marked `recalling`.
    #[doc(hidden)]
    pub fn debug_any_file_lease_recalling(&self) -> bool {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .inodes
            .values()
            .any(|e| e.lease.is_some_and(|l| l.recalling))
    }

    /// Number of distinct lease targets currently tracked as possible orphans.
    #[doc(hidden)]
    pub fn debug_possible_orphan_count(&self) -> usize {
        let rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
        rs.possible_orphans.len()
    }

    // -----------------------------------------------------------------------
    // Namespace operations & Directory leases (V3, B:F15.2)
    // -----------------------------------------------------------------------

    /// Acquire a directory lease on `dir_inode` carrying a reserved inode range.
    ///
    /// If `dir_inode` (or an ancestor directory covering it) is already leased, returns its
    /// existing epoch with zero RPCs.
    pub fn acquire_dir_lease(
        &self,
        dir_inode: InodeId,
    ) -> Result<DirLeaseEpoch, VolumeClientError> {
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

        let resp = self.rpc(VolumeRequest::Lookup {
            parent,
            name: name.to_owned(),
        })?;
        match resp {
            VolumeResponse::Attr { attr } => {
                self.update_cached_attr_only(&attr);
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
        if let Some(root) = self.dir_leases.unpublished_file_root(inode) {
            self.flush_dir_batch(root)?;
        }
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

    fn create_entry(
        &self,
        parent: InodeId,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
        kind: NewEntry<'_>,
    ) -> Result<InodeAttr, VolumeClientError> {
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
                    self.dir_leases
                        .complete_flush_batch(batch.root_dir, &batch.ops);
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
    fn drain_local_recalls_for_sync(&self) -> (u32, Option<VolumeClientError>, bool) {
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

    fn handle_dir_recall_inner(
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

    fn give_up_dir_recall(
        &self,
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
        _guard: &ActiveRecallGuard<'_>,
    ) -> Result<DirRecallOutcome, VolumeClientError> {
        let _ = self.release_dir_lease_epoch(dir_inode, epoch)?;
        Ok(DirRecallOutcome::Revoked { dir_inode, epoch })
    }

    /// Flush, release, and re-acquire a directory lease when its reserved inode range fills up.
    fn replenish_dir_lease(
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

    // -----------------------------------------------------------------------
    // File close-to-open open / read / write / close / fsync / truncate
    // -----------------------------------------------------------------------

    /// Open `inode` with `flags`.
    ///
    /// - Revalidates inode metadata and extent versions from the service unless already
    ///   holding a valid `Exclusive` lease (or opening an unpublished local dir-lease file).
    /// - Acquires an `Exclusive` or `SharedWrite` lease when opened for write.
    pub fn open(&self, inode: InodeId, flags: OpenFlags) -> Result<OpenHandle, VolumeClientError> {
        // Fast path: unpublished file created under our active directory lease, OR file on
        // which we already hold an active exclusive lease (no revalidation RPC needed!).
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.inodes.get_mut(&inode) {
                if entry.attr.kind == FileKind::Symlink {
                    return Err(VolumeClientError::InvalidArgument(
                        "cannot open symlink inode for data".into(),
                    ));
                }
                let fast_ok = entry.created_under_dir_lease.is_some()
                    || (entry.has_active_exclusive_lease()
                        && flags.requested_lease != Some(LeaseMode::SharedWrite));
                if fast_ok {
                    if flags.read {
                        entry.open_read_handles += 1;
                    }
                    if flags.write {
                        entry.open_write_handles += 1;
                    }
                    let handle = cache.alloc_handle(inode, flags);
                    drop(cache);
                    if flags.truncate && flags.write {
                        self.truncate(inode, 0)?;
                    }
                    return Ok(handle);
                }
            }
        }

        if flags.write {
            let handle = {
                let acquire_guard = InFlightAcquireGuard::try_enter(
                    &self.recall_state,
                    LeaseTarget::File(inode),
                    self.config.job_id,
                )?;
                let (mode, epoch, size, extents) =
                    match self.acquire_write_lease(inode, flags.requested_lease, &acquire_guard) {
                        Ok(res) => res,
                        Err(err) => {
                            drop(acquire_guard);
                            let _ = self.release_file_lease_guarded(inode, None, false, true);
                            let _ = self.maybe_release_idle_lease(inode);
                            return Err(err);
                        }
                    };

                let need_attr = {
                    let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    !cache.inodes.contains_key(&inode)
                };
                let attr = if need_attr {
                    match self.fetch_getattr(inode) {
                        Ok((a, _)) => a,
                        Err(err) => {
                            drop(acquire_guard);
                            let _ = self.release_file_lease_if_idle(inode, Some(epoch));
                            return Err(err);
                        }
                    }
                } else {
                    let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    let mut a = cache.inodes[&inode].attr.clone();
                    a.size = size;
                    a
                };

                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                if cache
                    .inodes
                    .get(&inode)
                    .and_then(|e| e.lease)
                    .is_some_and(|l| l.recalling && l.epoch >= epoch)
                {
                    return Err(VolumeClientError::LeasePendingRecall {
                        inode,
                        holder_job_id: self.config.job_id,
                    });
                }
                let entry = cache
                    .inodes
                    .entry(inode)
                    .or_insert_with(|| InodeCacheEntry::new(attr.clone(), Vec::new()));
                entry.apply_revalidated(attr, extents);
                if entry.lease.is_none_or(|l| l.epoch < epoch) {
                    entry.lease = Some(ActiveFileLease {
                        mode,
                        epoch,
                        recalling: false,
                    });
                    entry.lease_revoked = false;
                }
                if flags.read {
                    entry.open_read_handles += 1;
                }
                entry.open_write_handles += 1;
                cache.alloc_handle(inode, flags)
            };

            if flags.truncate {
                self.truncate(inode, 0)?;
            }
            return Ok(handle);
        }

        // Read-only open without an exclusive lease: revalidate metadata & extents from service.
        let (attr, extents) = self.fetch_getattr(inode)?;
        if attr.kind == FileKind::Symlink {
            return Err(VolumeClientError::InvalidArgument(
                "cannot open symlink inode for data".into(),
            ));
        }
        let handle = {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let entry = cache
                .inodes
                .entry(inode)
                .or_insert_with(|| InodeCacheEntry::new(attr.clone(), Vec::new()));
            entry.apply_revalidated(attr, extents);
            entry.open_read_handles += 1;
            cache.alloc_handle(inode, flags)
        };
        Ok(handle)
    }

    /// Read up to `len` bytes starting at `offset` from an open file handle.
    ///
    /// Consults the local dirty overlay first, then cached clean extents, then [`BlobReader`]
    /// (never holding cache locks across blob reads), zero-filling sparse holes.
    pub fn read(
        &self,
        handle: OpenHandle,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, VolumeClientError> {
        let (inode, effective_size) = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let open = cache
                .handles
                .get(&handle)
                .ok_or(VolumeClientError::InvalidHandle(handle))?;
            if !open.flags.read {
                return Err(VolumeClientError::PermissionDenied(
                    "handle not opened for read".into(),
                ));
            }
            let entry = cache
                .inodes
                .get(&open.inode)
                .ok_or_else(|| VolumeClientError::NotFound(format!("inode {}", open.inode)))?;
            (open.inode, entry.local_size)
        };

        if len == 0 || offset >= effective_size {
            return Ok(Vec::new());
        }
        let read_len = len.min((effective_size - offset) as usize);
        let mut out = vec![0u8; read_len];

        let mut cursor = 0usize;
        while cursor < read_len {
            let cur_off = offset + cursor as u64;
            let page_off = cur_off & !(EXTENT_ALIGN - 1);
            let in_page = (cur_off - page_off) as usize;
            let step = (PAGE_SIZE - in_page).min(read_len - cursor);

            enum PageLookup {
                Copied(usize),
                Hole(usize),
                NeedFetch {
                    ext_offset: u64,
                    ext_version: u64,
                    copy_n: usize,
                    backing: ExtentBacking,
                },
            }

            let action = {
                let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                let entry = cache
                    .inodes
                    .get(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                if let Some(dirty) = entry.dirty_pages.get(&page_off) {
                    out[cursor..cursor + step]
                        .copy_from_slice(&dirty.data[in_page..in_page + step]);
                    PageLookup::Copied(step)
                } else if let Some(clean) = entry.find_clean_extent_covering(cur_off) {
                    let ext_rel = (cur_off - clean.extent.file_offset) as usize;
                    let ext_avail = (clean.extent.len as usize).saturating_sub(ext_rel);
                    let copy_n = step.min(ext_avail);
                    if let Some(ref bytes) = clean.bytes {
                        let actual_n = copy_n.min(bytes.len().saturating_sub(ext_rel));
                        out[cursor..cursor + actual_n]
                            .copy_from_slice(&bytes[ext_rel..ext_rel + actual_n]);
                        PageLookup::Copied(copy_n)
                    } else {
                        PageLookup::NeedFetch {
                            ext_offset: clean.extent.file_offset,
                            ext_version: clean.extent.version,
                            copy_n,
                            backing: clean.extent.backing.clone(),
                        }
                    }
                } else {
                    // Advance only up to the next clean extent within this page (if any), so a
                    // sub-page hole never skips a following extent inside the same 4 KiB page.
                    let hole_n = entry
                        .clean_extents
                        .range((cur_off + 1)..)
                        .next()
                        .map(|(&next_off, _)| (next_off - cur_off).min(step as u64) as usize)
                        .unwrap_or(step);
                    PageLookup::Hole(hole_n)
                }
            };

            let advance = match action {
                PageLookup::Copied(n) | PageLookup::Hole(n) => n,
                PageLookup::NeedFetch {
                    ext_offset,
                    ext_version,
                    copy_n,
                    backing,
                } => {
                    let fetched = self.read_backing(&backing)?;
                    let ext_rel = (cur_off - ext_offset) as usize;
                    let actual_n = copy_n.min(fetched.len().saturating_sub(ext_rel));
                    out[cursor..cursor + actual_n]
                        .copy_from_slice(&fetched[ext_rel..ext_rel + actual_n]);

                    let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = cache.inodes.get_mut(&inode) {
                        entry.populate_clean_bytes(ext_offset, ext_version, fetched);
                    }
                    copy_n
                }
            };

            cursor += advance.max(1);
        }

        Ok(out)
    }

    /// Write `data` at `offset` (or EOF when opened with `append`) through an open handle.
    ///
    /// Buffers 100% locally in 4 KiB-aligned dirty pages recording each extent's base version
    /// with ZERO service RPCs while holding an active lease (or under a directory lease).
    pub fn write(
        &self,
        handle: OpenHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, VolumeClientError> {
        let (written, _) = self.write_impl(handle, offset, false, data)?;
        Ok(written)
    }

    /// Append `data` at the current local EOF of `handle`'s inode and return
    /// `(bytes_written, new_file_end)`.
    ///
    /// Acquires a write lease first if needed so the EOF reflects the latest server size,
    /// then writes at `local_size` and returns the post-write end offset. Callers wanting
    /// concurrent `O_APPEND` atomicity across threads serialize calls per inode (for example
    /// via `VolumeFsState::append_lock`) outside `self.cache` so no lock is held across RPCs.
    pub fn write_append(
        &self,
        handle: OpenHandle,
        data: &[u8],
    ) -> Result<(usize, u64), VolumeClientError> {
        self.write_impl(handle, 0, true, data)
    }

    fn write_impl(
        &self,
        handle: OpenHandle,
        offset: u64,
        force_append: bool,
        data: &[u8],
    ) -> Result<(usize, u64), VolumeClientError> {
        let (inode, append, is_recalling, needs_lease, initial_size) = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let open = cache
                .handles
                .get(&handle)
                .ok_or(VolumeClientError::InvalidHandle(handle))?;
            if !open.flags.write {
                return Err(VolumeClientError::PermissionDenied(
                    "handle not opened for write".into(),
                ));
            }
            let entry = cache
                .inodes
                .get(&open.inode)
                .ok_or_else(|| VolumeClientError::NotFound(format!("inode {}", open.inode)))?;
            let is_recalling =
                entry.created_under_dir_lease.is_none() && entry.lease.is_some_and(|l| l.recalling);
            let needs_lease = entry.created_under_dir_lease.is_none() && !entry.has_active_lease();
            (
                open.inode,
                force_append || open.flags.append,
                is_recalling,
                needs_lease,
                entry.local_size,
            )
        };

        if data.is_empty() {
            return Ok((0, if append { initial_size } else { offset }));
        }

        // Refuse writes while a recall is actively in progress on this inode so a concurrent
        // write cannot re-acquire the same epoch and clear `recalling`.
        if is_recalling {
            return Err(VolumeClientError::LeasePendingRecall {
                inode,
                holder_job_id: self.config.job_id,
            });
        }

        // If the lease was previously recalled or stripped (e.g. after a clone), acquire a
        // fresh write lease before buffering new writes.
        if needs_lease {
            let acquire_guard = InFlightAcquireGuard::try_enter(
                &self.recall_state,
                LeaseTarget::File(inode),
                self.config.job_id,
            )?;
            let (mode, epoch, size, extents) =
                match self.acquire_write_lease(inode, None, &acquire_guard) {
                    Ok(res) => res,
                    Err(err) => {
                        drop(acquire_guard);
                        let _ = self.release_file_lease_guarded(inode, None, false, true);
                        return Err(err);
                    }
                };
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.inodes.get_mut(&inode) {
                if entry.lease.is_some_and(|l| l.recalling && l.epoch >= epoch) {
                    return Err(VolumeClientError::LeasePendingRecall {
                        inode,
                        holder_job_id: self.config.job_id,
                    });
                }
                let mut attr = entry.attr.clone();
                attr.size = size;
                entry.apply_revalidated(attr, extents);
                if entry.lease.is_none_or(|l| l.epoch < epoch) {
                    entry.lease = Some(ActiveFileLease {
                        mode,
                        epoch,
                        recalling: false,
                    });
                    entry.lease_revoked = false;
                }
            }
        }

        let start_offset = if append {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache
                .inodes
                .get(&inode)
                .map(|e| e.local_size)
                .unwrap_or(offset)
        } else {
            offset
        };

        let now_ms = now_unix_ms();
        let mut cursor = 0usize;
        while cursor < data.len() {
            let cur_off = start_offset + cursor as u64;
            let page_off = cur_off & !(EXTENT_ALIGN - 1);
            let in_page = (cur_off - page_off) as usize;
            let step = (PAGE_SIZE - in_page).min(data.len() - cursor);
            let slice = &data[cursor..cursor + step];
            let full_page = in_page == 0 && step == PAGE_SIZE;

            // Fast path: page already dirty, full-page overwrite, cached clean extent, or hole.
            let need_fetch: Option<(u64, u64, ExtentBacking)> = {
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                let entry = cache
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;

                if entry.dirty_pages.contains_key(&page_off) || full_page {
                    entry.write_dirty_page(page_off, in_page, slice, None, now_ms);
                    None
                } else if let Some(clean) = entry.find_clean_extent_covering(page_off) {
                    let ext_off = clean.extent.file_offset;
                    let ext_ver = clean.extent.version;
                    let ext_len = clean.extent.len;
                    if let Some(ref bytes) = clean.bytes {
                        let rel = (page_off - ext_off) as usize;
                        let avail = (ext_len as usize)
                            .saturating_sub(rel)
                            .min(bytes.len().saturating_sub(rel))
                            .min(PAGE_SIZE);
                        let existing_copy = bytes[rel..rel + avail].to_vec();
                        entry.write_dirty_page(
                            page_off,
                            in_page,
                            slice,
                            Some((&existing_copy, avail, ext_ver)),
                            now_ms,
                        );
                        None
                    } else {
                        Some((ext_off, ext_ver, clean.extent.backing.clone()))
                    }
                } else {
                    // Sparse hole or beyond EOF: zero-initialized dirty page with base_version 0.
                    entry.write_dirty_page(page_off, in_page, slice, None, now_ms);
                    None
                }
            };

            if let Some((ext_off, ext_ver, backing)) = need_fetch {
                let fetched = self.read_backing(&backing)?;
                let rel = (page_off - ext_off) as usize;
                let avail = fetched.len().saturating_sub(rel).min(PAGE_SIZE);
                let page_bytes = &fetched[rel..rel + avail];

                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                let entry = cache
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                entry.populate_clean_bytes(ext_off, ext_ver, fetched.clone());
                entry.write_dirty_page(
                    page_off,
                    in_page,
                    slice,
                    Some((page_bytes, avail, ext_ver)),
                    now_ms,
                );
            }

            cursor += step;
        }

        let new_end = start_offset.saturating_add(data.len() as u64);
        Ok((data.len(), new_end))
    }

    /// Close an open file handle.
    ///
    /// For files known to the service, publishes dirty extents and times (when dirty) and
    /// releases the file lease once no write handles, writable shared mappings, or local
    /// locks remain. For unpublished files created under an active directory lease, keeps
    /// dirty extents attached to the pending directory batch (zero per-file RPCs).
    pub fn close(&self, handle: OpenHandle) -> Result<(), VolumeClientError> {
        let (inode, was_write, is_unpublished_dir_file) = {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let open = cache
                .handles
                .remove(&handle)
                .ok_or(VolumeClientError::InvalidHandle(handle))?;
            let is_unpublished = if let Some(entry) = cache.inodes.get_mut(&open.inode) {
                if open.flags.read {
                    entry.open_read_handles = entry.open_read_handles.saturating_sub(1);
                }
                if open.flags.write {
                    entry.open_write_handles = entry.open_write_handles.saturating_sub(1);
                }
                entry.drop_unreferenced_unlinked_dirty();
                entry.created_under_dir_lease.is_some()
            } else {
                false
            };
            (open.inode, open.flags.write, is_unpublished)
        };

        if is_unpublished_dir_file {
            // Stays batched inside the active directory lease until batch cap/age, fsync, or recall.
            return Ok(());
        }

        if was_write {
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
        }

        // Release file lease when no writers, writable shared mappings, or local locks remain.
        self.maybe_release_idle_lease(inode)?;
        Ok(())
    }

    /// Synchronize an open file handle to durable storage (`fsync`).
    ///
    /// Flushes parent directory creation if the file was created locally under an unpublished
    /// directory lease (`B:F15.2`), then publishes dirty extents and waits for durability
    /// according to [`VolumeFsyncMode`].
    pub fn fsync(&self, handle: OpenHandle) -> Result<(), VolumeClientError> {
        let inode = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache
                .handles
                .get(&handle)
                .ok_or(VolumeClientError::InvalidHandle(handle))?
                .inode
        };
        self.fsync_file(inode)
    }

    /// Synchronize `inode` directly (`B:F15.2`).
    pub fn fsync_file(&self, inode: InodeId) -> Result<(), VolumeClientError> {
        // SQLite journal requirement (`B:F15.2`): if this file's creation is still pending in a
        // directory lease batch, flush that parent directory batch FIRST.
        if let Some(root_dir) = self.dir_leases.unpublished_file_root(inode) {
            self.flush_dir_batch(root_dir)?;
        }

        match self.config.fsync_mode {
            VolumeFsyncMode::RemoteDurable => {
                let _ = self.publish_inode_internal(inode, usize::MAX, false)?;
                self.uploader.sync_durable()?;
                Ok(())
            }
            VolumeFsyncMode::LocalOnly => {
                // Local-only fsync acknowledges without waiting for remote upload/publish.
                Ok(())
            }
        }
    }

    /// Explicitly publish all unpublished dirty extents for `inode` right now.
    pub fn publish_dirty(&self, inode: InodeId) -> Result<u64, VolumeClientError> {
        let stats = self.publish_inode_internal(inode, usize::MAX, false)?;
        Ok(stats.bytes_published)
    }

    /// Truncate `inode` to `new_size`.
    pub fn truncate(&self, inode: InodeId, new_size: u64) -> Result<InodeAttr, VolumeClientError> {
        if let Some(res) = self
            .dir_leases
            .with_unpublished_file_unflushed(inode, |root| {
                // Locally created unpublished file with no in-flight batch flush: truncate directly
                // in cache and record the explicit unpublished-size marker.
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = cache.inodes.get_mut(&inode)
                    && entry.attr.kind == FileKind::Regular
                {
                    entry.truncate_local(new_size);
                    entry.unpublished_size = true;
                    let now = now_unix_ms();
                    entry.dirty_mtime_unix_ms = Some(now);
                    let mut attr = entry.attr.clone();
                    attr.size = entry.local_size;
                    attr.mtime_unix_ms = now;
                    Ok(attr)
                } else {
                    Err(root)
                }
            })
        {
            match res {
                Ok(attr) => return Ok(attr),
                Err(root) => {
                    self.flush_dir_batch(root)?;
                }
            }
        }

        // Read the active lease epoch without mutating local dirty pages/size yet so a
        // rejected Truncate RPC never corrupts cached file length or discards dirty data.
        let lease_epoch = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache
                .inodes
                .get(&inode)
                .and_then(|entry| entry.lease.map(|l| l.epoch))
        };

        let resp = self.rpc(VolumeRequest::Truncate {
            inode,
            new_size,
            lease_epoch,
            mtime_unix_ms: now_unix_ms(),
        })?;
        match resp {
            VolumeResponse::Attr { attr } => {
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = cache.inodes.get_mut(&inode) {
                    entry.truncate_local(new_size);
                    entry.unpublished_size = false;
                    entry.pending_trailing_truncate = false;
                    entry.attr = attr.clone();
                    entry.local_size = new_size;
                }
                Ok(attr)
            }
            _ => Err(VolumeClientError::UnexpectedResponse("Attr")),
        }
    }

    // -----------------------------------------------------------------------
    // Writable shared mappings & msync/munmap_shared (`B:F14.3`)
    // -----------------------------------------------------------------------

    /// Gate creation of a writable shared mapping (`MAP_SHARED | PROT_WRITE`) on `inode`.
    ///
    /// Allowed ONLY when holding an active, non-recalling `Exclusive` lease on `inode`;
    /// returns `Err(VolumeClientError::SharedMmapRefused)` otherwise so SQLite WAL fails
    /// loudly instead of silently corrupting (`B:F14.3`).
    pub fn mmap_shared_writable(&self, inode: InodeId) -> Result<(), VolumeClientError> {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = cache.inodes.get_mut(&inode) else {
            return Err(VolumeClientError::SharedMmapRefused);
        };
        if !entry.has_active_exclusive_lease() {
            return Err(VolumeClientError::SharedMmapRefused);
        }
        entry.writable_shared_mmaps += 1;
        entry.shared_mmap_revoked = false;
        Ok(())
    }

    /// Synchronize dirty data for a shared mapping (`msync`) immediately.
    pub fn msync(&self, inode: InodeId) -> Result<(), VolumeClientError> {
        let _ = self.publish_inode_internal(inode, usize::MAX, false)?;
        Ok(())
    }

    /// Unmap a writable shared mapping (`munmap`), immediately publishing dirty data first.
    pub fn munmap_shared(&self, inode: InodeId) -> Result<(), VolumeClientError> {
        let _ = self.publish_inode_internal(inode, usize::MAX, false)?;
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.inodes.get_mut(&inode) {
                entry.writable_shared_mmaps = entry.writable_shared_mmaps.saturating_sub(1);
                entry.drop_unreferenced_unlinked_dirty();
            }
        }
        self.maybe_release_idle_lease(inode)?;
        Ok(())
    }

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

    fn handle_file_recall_inner(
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

    fn give_up_file_recall(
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

    fn process_recall_notices(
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

    // -----------------------------------------------------------------------
    // Clone & Resume snapshot state (`A:F9.4`, `contracts.md` section 3)
    // -----------------------------------------------------------------------

    /// Export volume reference, held lease epochs, local locks, open handles, and unpublished
    /// dirty deltas carrying their base extent versions for inclusion in a sandbox manifest.
    pub fn export_mount_state(&self) -> VolumeMountSnapshot {
        let session_info = self.session.info();
        let held_dir_leases = self.dir_leases.export_snapshot();

        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let mut held_file_leases = Vec::new();
        let mut dirty_inodes = Vec::new();
        let mut local_locks = Vec::new();

        for (&inode, entry) in &cache.inodes {
            if let Some(lease) = entry.lease {
                held_file_leases.push(SnapshotFileLease {
                    inode,
                    mode: lease.mode,
                    epoch: lease.epoch,
                });
            }
            if entry.needs_publish() {
                let dirty_extents = entry
                    .dirty_pages
                    .iter()
                    .map(|(&file_offset, p)| SnapshotDirtyExtent {
                        file_offset,
                        data: p.data.clone(),
                        valid_len: p.valid_len,
                        base_extent_version: p.base_version,
                        strict_version_check: p.strict_version_check,
                    })
                    .collect();
                dirty_inodes.push(SnapshotDirtyInode {
                    inode,
                    attr: entry.attr.clone(),
                    local_size: entry.local_size,
                    dirty_mtime_unix_ms: entry.dirty_mtime_unix_ms,
                    dirty_extents,
                });
            }
            if !entry.local_locks.is_empty() {
                local_locks.push(SnapshotInodeLocks {
                    inode,
                    locks: entry.local_locks.export_locks(),
                });
            }
        }

        held_file_leases.sort_by_key(|l| l.inode);
        dirty_inodes.sort_by_key(|d| d.inode);
        local_locks.sort_by_key(|l| l.inode);

        let mut open_handles: Vec<SnapshotOpenHandle> = cache
            .handles
            .iter()
            .map(|(&handle, open)| {
                let has_writable_shared_mmap = cache
                    .inodes
                    .get(&open.inode)
                    .is_some_and(|e| e.writable_shared_mmaps > 0);
                SnapshotOpenHandle {
                    handle,
                    inode: open.inode,
                    flags: open.flags,
                    has_writable_shared_mmap,
                }
            })
            .collect();
        open_handles.sort_by_key(|h| h.handle);

        VolumeMountSnapshot {
            version: VOLUME_SNAPSHOT_VERSION,
            volume_id: session_info.volume_id,
            job_id: session_info.job_id,
            placement_epoch: session_info.placement_epoch,
            next_seq: session_info.next_seq,
            fsync_mode: self.config.fsync_mode,
            held_file_leases,
            held_dir_leases,
            dirty_inodes,
            local_locks,
            open_handles,
            next_handle: cache.next_handle,
        }
    }

    /// Restore a mount in **Resume** mode (stop/resume, move, or warden upgrade).
    ///
    /// Keeps the sandbox's `job_id`, held file/directory leases, local locks, and unpublished
    /// dirty extents, opens a fresh session at `new_epoch`, and re-presents all held leases.
    /// Any leases the service reports as revoked are cleanly reconciled without losing dirty data.
    pub fn restore_resume(
        state: &VolumeMountSnapshot,
        new_epoch: PlacementEpoch,
        transport: T,
        uploader: U,
        reader: R,
    ) -> Result<(Self, Vec<HeldLease>), VolumeClientError> {
        let mut config = MountConfig::new(state.volume_id, state.job_id, new_epoch)
            .with_fsync_mode(state.fsync_mode);
        config.placement_epoch = new_epoch;

        let initial_leases = state.held_leases();
        let (session, revoked_leases) = VolumeSession::open_with_options(
            state.volume_id,
            state.job_id,
            new_epoch,
            initial_leases,
            transport,
            config.max_reconnect_retries,
            state.next_seq.max(1),
        )?;

        let mut revoked_files = HashSet::new();
        let mut revoked_dirs = HashSet::new();
        for r in &revoked_leases {
            match *r {
                HeldLease::File { inode, .. } => {
                    revoked_files.insert(inode);
                }
                HeldLease::Dir { dir_inode, .. } => {
                    revoked_dirs.insert(dir_inode);
                }
            }
        }

        let dir_leases = DirLeaseManager::new(config.dir_lease);
        dir_leases.restore_from_snapshot(&state.held_dir_leases, &revoked_dirs)?;

        let mut cache_state = VolumeCacheState::new();
        cache_state.next_handle = state.next_handle.max(1);

        // Seed pending names before restoring dirty inodes and opening handles.
        for dl in &state.held_dir_leases {
            if revoked_dirs.contains(&dl.root_dir) {
                continue;
            }
            for op in &dl.pending_ops {
                if let DirBatchOp::Symlink {
                    parent,
                    name,
                    inode,
                    ..
                }
                | DirBatchOp::Mkdir {
                    parent,
                    name,
                    inode,
                    ..
                }
                | DirBatchOp::CreateFile {
                    parent,
                    name,
                    inode,
                    ..
                } = op
                    && let LocalLookupResult::Hit(attr) = dir_leases.lookup_local(*parent, name)
                    && attr.inode == *inode
                {
                    cache_state
                        .inodes
                        .insert(*inode, InodeCacheEntry::new(attr, Vec::new()));
                }
            }
        }

        // Rebuild dirty inodes.
        let mut restored_dirty_inodes = HashSet::new();
        for di in &state.dirty_inodes {
            restored_dirty_inodes.insert(di.inode);
            let mut entry = InodeCacheEntry::new(di.attr.clone(), Vec::new());
            entry.local_size = di.local_size;
            entry.dirty_mtime_unix_ms = di.dirty_mtime_unix_ms;
            if di.dirty_extents.is_empty() {
                // `export_mount_state` emits a `SnapshotDirtyInode` only when
                // `entry.has_unpublished_state()`, so an empty `dirty_extents` list unambiguously
                // identifies a size-only unpublished inode even if its directory lease was
                // revoked before snapshot or during `restore_resume`.
                entry.unpublished_size = true;
            }
            for de in &di.dirty_extents {
                let mut page_buf = vec![0u8; PAGE_SIZE];
                let copy_len = de.data.len().min(PAGE_SIZE);
                page_buf[..copy_len].copy_from_slice(&de.data[..copy_len]);
                entry.dirty_pages.insert(
                    de.file_offset,
                    DirtyPage {
                        data: page_buf,
                        valid_len: de.valid_len.min(PAGE_SIZE as u32),
                        base_version: de.base_extent_version,
                        strict_version_check: de.strict_version_check,
                        write_gen: entry.next_page_gen,
                        dirty_ranges: Vec::new(),
                        subpage_ranges_exact: false,
                        last_snapshot_gen: 0,
                    },
                );
                entry.next_page_gen += 1;
            }
            cache_state.inodes.insert(di.inode, entry);
        }

        // Restore surviving file leases (and mark revoked ones cleanly).
        for fl in &state.held_file_leases {
            let entry = cache_state.inodes.entry(fl.inode).or_insert_with(|| {
                InodeCacheEntry::new(placeholder_regular_attr(fl.inode), Vec::new())
            });
            if revoked_files.contains(&fl.inode) {
                entry.mark_lease_revoked_preserve_dirty();
            } else {
                entry.lease = Some(ActiveFileLease {
                    mode: fl.mode,
                    epoch: fl.epoch,
                    recalling: false,
                });
            }
        }

        // Restore local locks on surviving exclusive leases.
        for ll in &state.local_locks {
            if !revoked_files.contains(&ll.inode)
                && let Some(entry) = cache_state.inodes.get_mut(&ll.inode)
                && entry.has_active_exclusive_lease()
            {
                entry.local_locks.import_locks(&ll.locks);
            }
        }

        // Restore open handles.
        for oh in &state.open_handles {
            cache_state.handles.insert(
                oh.handle,
                crate::cache::OpenFileEntry {
                    inode: oh.inode,
                    flags: oh.flags,
                },
            );
            let entry = cache_state.inodes.entry(oh.inode).or_insert_with(|| {
                InodeCacheEntry::new(placeholder_regular_attr(oh.inode), Vec::new())
            });
            if oh.flags.read {
                entry.open_read_handles += 1;
            }
            if oh.flags.write {
                entry.open_write_handles += 1;
            }
            if oh.has_writable_shared_mmap && entry.has_active_exclusive_lease() {
                entry.writable_shared_mmaps += 1;
            }
        }

        for dl in &state.held_dir_leases {
            if revoked_dirs.contains(&dl.root_dir) {
                continue;
            }
            for op in &dl.pending_ops {
                if let DirBatchOp::CreateFile { inode, .. } | DirBatchOp::Symlink { inode, .. } = op
                    && let Some(entry) = cache_state.inodes.get_mut(inode)
                {
                    entry.created_under_dir_lease = Some(dl.root_dir);
                    if restored_dirty_inodes.contains(inode) {
                        entry.unpublished_size = true;
                    }
                }
            }
        }

        let mount = Self {
            config,
            session,
            uploader,
            reader,
            cache: Mutex::new(cache_state),
            dir_leases,
            #[cfg(test)]
            before_cache_insert: Mutex::new(None),
            recall_state: Mutex::new(LeaseRecallState::default()),
            recall_done_cv: Condvar::new(),
        };
        Ok((mount, revoked_leases))
    }

    /// Restore a mount in **Clone** mode (create from template or fork, `A:F9.4`).
    ///
    /// - Assigns `new_job_id` and opens a fresh session at `new_epoch` with **NO** leases.
    /// - Strips ALL inherited file leases, directory leases, local locks, and writable shared
    ///   mappings (a clone NEVER inherits its parent's leases!).
    /// - Converts unpublished dirty deltas into ordinary unleased local dirty data keeping
    ///   their original `base_extent_version`s with `strict_version_check = true`, so any
    ///   later publish MUST acquire a fresh lease and fails cleanly with
    ///   [`VolumeClientError::ExtentVersionConflict`] if the underlying extent changed (`A:F9.4`).
    pub fn restore_clone(
        state: &VolumeMountSnapshot,
        new_job_id: JobId,
        new_epoch: PlacementEpoch,
        transport: T,
        uploader: U,
        reader: R,
    ) -> Result<Self, VolumeClientError> {
        let config = MountConfig::new(state.volume_id, new_job_id, new_epoch)
            .with_fsync_mode(state.fsync_mode);

        // Clone presents ZERO inherited leases to the volume service.
        let (session, _revoked) = VolumeSession::open_with_retries(
            state.volume_id,
            new_job_id,
            new_epoch,
            Vec::new(),
            transport,
            config.max_reconnect_retries,
        )?;

        let dir_leases = DirLeaseManager::new(config.dir_lease);
        let mut cache_state = VolumeCacheState::new();
        cache_state.next_handle = state.next_handle.max(1);

        // Convert all unpublished dirty extents into unleased dirty pages carrying strict
        // base-version guards (`A:F9.4`).
        for di in &state.dirty_inodes {
            let mut entry = InodeCacheEntry::new(di.attr.clone(), Vec::new());
            entry.local_size = di.local_size;
            entry.dirty_mtime_unix_ms = di.dirty_mtime_unix_ms;
            entry.lease = None;
            entry.lease_revoked = false;
            entry.created_under_dir_lease = None;
            entry.writable_shared_mmaps = 0;
            entry.local_locks.clear();

            for de in &di.dirty_extents {
                let mut page_buf = vec![0u8; PAGE_SIZE];
                let copy_len = de.data.len().min(PAGE_SIZE);
                page_buf[..copy_len].copy_from_slice(&de.data[..copy_len]);
                entry.dirty_pages.insert(
                    de.file_offset,
                    DirtyPage {
                        data: page_buf,
                        valid_len: de.valid_len.min(PAGE_SIZE as u32),
                        base_version: de.base_extent_version,
                        strict_version_check: true,
                        write_gen: entry.next_page_gen,
                        dirty_ranges: Vec::new(),
                        subpage_ranges_exact: false,
                        last_snapshot_gen: 0,
                    },
                );
                entry.next_page_gen += 1;
            }
            cache_state.inodes.insert(di.inode, entry);
        }

        // Restore open handles without inheriting leases or writable shared mappings.
        for oh in &state.open_handles {
            cache_state.handles.insert(
                oh.handle,
                crate::cache::OpenFileEntry {
                    inode: oh.inode,
                    flags: oh.flags,
                },
            );
            let entry = cache_state.inodes.entry(oh.inode).or_insert_with(|| {
                InodeCacheEntry::new(placeholder_regular_attr(oh.inode), Vec::new())
            });
            if oh.flags.read {
                entry.open_read_handles += 1;
            }
            if oh.flags.write {
                entry.open_write_handles += 1;
            }
        }

        Ok(Self {
            config,
            session,
            uploader,
            reader,
            cache: Mutex::new(cache_state),
            dir_leases,
            #[cfg(test)]
            before_cache_insert: Mutex::new(None),
            recall_state: Mutex::new(LeaseRecallState::default()),
            recall_done_cv: Condvar::new(),
        })
    }

    // -----------------------------------------------------------------------
    // Internal helpers (zero locks held across transport / blob I/O)
    // -----------------------------------------------------------------------

    fn rpc(&self, req: VolumeRequest) -> Result<VolumeResponse, VolumeClientError> {
        let res = self.session.call(req);
        self.reconcile_session_revocations();
        res
    }

    fn rpc_reporting_disconnect(
        &self,
        req: VolumeRequest,
    ) -> (Result<VolumeResponse, VolumeClientError>, bool) {
        let outcome = self.session.call_reporting_disconnect(req);
        self.reconcile_session_revocations();
        outcome
    }

    fn reconcile_session_revocations(&self) {
        let revoked = self.session.drain_revoked_leases();
        if !revoked.is_empty() {
            self.apply_revoked_leases(&revoked);
        }
    }

    fn apply_revoked_leases(&self, revoked: &[HeldLease]) {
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

    fn fetch_remaining_extents(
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

    fn fetch_getattr(&self, inode: InodeId) -> Result<(InodeAttr, Vec<Extent>), VolumeClientError> {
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

    fn update_cached_attr_only(&self, attr: &InodeAttr) {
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
    fn evict_deleted_inode(&self, inode: InodeId) {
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

    fn read_backing(&self, backing: &ExtentBacking) -> Result<Vec<u8>, VolumeClientError> {
        match backing {
            ExtentBacking::Blob(slice) => {
                self.reader
                    .read_extent(&slice.blob_id, slice.offset, slice.len)
            }
            ExtentBacking::External(ext) => self.reader.read_external_extent(ext),
        }
    }

    fn send_acquire_file_lease_once(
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
    fn acquire_write_lease(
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
        match self.send_acquire_file_lease_once(inode, first_mode) {
            Ok(granted) => Ok(granted),
            Err(VolumeClientError::LeasePendingRecall { .. })
                if requested_mode.is_none() && first_mode == LeaseMode::Exclusive =>
            {
                self.send_acquire_file_lease_once(inode, LeaseMode::SharedWrite)
            }
            Err(err) => Err(err),
        }
    }

    /// Pack dirty page snapshots contiguously into one `upload_extent_data` call and return
    /// coalesced [`UploadedExtentRun`] descriptors referencing slices of the uploaded blob.
    fn upload_dirty_snapshots(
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
    fn publish_inode_internal(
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
    fn release_ephemeral_lease(&self, inode: InodeId, lease_epoch: LeaseEpoch) {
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
    fn rebase_conflicting_chunk(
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

    fn clear_recalling_flag(&self, inode: InodeId, epoch: LeaseEpoch) {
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
    fn maybe_release_idle_lease(&self, inode: InodeId) -> Result<(), VolumeClientError> {
        self.release_file_lease_if_idle(inode, None)
    }

    /// Release the file lease on `inode` only if no acquire is in flight for it, no recall is
    /// active or waiting for it, and the cached inode is idle (or absent when `expected_epoch`
    /// is `Some(epoch)` for an acquired-but-uninstalled epoch).
    fn release_file_lease_if_idle(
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
    fn release_file_lease_guarded(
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

    fn orphan_seq(&self) -> u64 {
        let rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
        rs.next_orphan_seq
    }

    fn record_possible_orphan(&self, target: LeaseTarget) {
        let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
        rs.next_orphan_seq = rs.next_orphan_seq.saturating_add(1);
        let seq = rs.next_orphan_seq;
        rs.possible_orphans.insert(target, seq);
    }

    fn clear_possible_orphan_on_acquire(&self, target: LeaseTarget, observed_seq: u64) {
        let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
        if rs
            .possible_orphans
            .get(&target)
            .is_some_and(|&seq| seq <= observed_seq)
        {
            rs.possible_orphans.remove(&target);
        }
    }

    fn record_pending_release(&self, item: PendingRelease) {
        let mut rs = self.recall_state.lock().unwrap_or_else(|e| e.into_inner());
        rs.pending_releases.insert(item);
    }

    fn clear_confirmed_pending_release(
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

    fn release_file_lease_epoch(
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
    fn maybe_release_idle_dir_lease(&self, dir_inode: InodeId) -> Result<(), VolumeClientError> {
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

    fn release_dir_lease_epoch(
        &self,
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
    ) -> Result<ReleaseOutcome, VolumeClientError> {
        let item = PendingRelease::Dir { dir_inode, epoch };
        self.record_pending_release(item);
        let removed_files = self.dir_leases.remove_lease_if_epoch(dir_inode, epoch);
        self.finish_release_dir_lease_epoch(dir_inode, epoch, removed_files)
    }

    fn finish_release_dir_lease_epoch(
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

    fn send_pending_release(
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

    fn flush_pending_releases_for_target(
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

fn is_transport_wide_failure(err: &VolumeClientError) -> bool {
    err.is_transient_disconnect()
        || matches!(
            err,
            VolumeClientError::Timeout | VolumeClientError::Ring(_) | VolumeClientError::BlobIo(_)
        )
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

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn placeholder_regular_attr(inode: InodeId) -> InodeAttr {
    InodeAttr {
        symlink_target: None,
        inode,
        parent: 1,
        kind: FileKind::Regular,
        mode: 0o644,
        uid: 0,
        gid: 0,
        size: 0,
        mtime_unix_ms: 0,
        atime_unix_ms: 0,
        nlink: 1,
    }
}
