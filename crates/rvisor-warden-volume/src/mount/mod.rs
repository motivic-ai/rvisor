//! Close-to-open shared volume mount (`SharedVolumeMount`).
//!
//! Coordinates [`VolumeSession`], [`VolumeCacheState`], [`LocalLockTable`], [`DirLeaseManager`],
//! recall-with-progress handling, writable shared mapping gating, and clone/resume snapshot
//! export and restore — all under `#![forbid(unsafe_code)]` with zero locks held across any
//! [`VolumeTransport`], [`BlobUploader`], or [`BlobReader`] call.

mod file_io;
mod locks;
mod namespace;
mod publish;
mod recall;
mod recall_state;
mod snapshot;

use std::sync::{Condvar, Mutex};

use rvisor_common::clock::{Clock, SystemClock};
use rvisor_protocol::{BlobId, JobId, PlacementEpoch};

use crate::cache::{InodeCacheEntry, VolumeCacheState};
use crate::dir_lease::{DirLeaseConfig, DirLeaseManager};
use crate::error::VolumeClientError;
use crate::proto::{
    ByteRangeLock, DirLeaseEpoch, FileKind, InodeAttr, InodeId, LeaseEpoch, LeaseMode, SnapshotId,
    VolumeFsyncMode, VolumeId, VolumeRequest, VolumeResponse,
};
use crate::recall::{DEFAULT_RECALL_CHUNK_BYTES, SharedMmapRecallPolicy};
use crate::session::{
    DEFAULT_MAX_RECONNECT_RETRIES, ReconnectOutcome, ReplayedAcquireTarget, SessionInfo,
    VolumeSession,
};
use crate::transport::{BlobReader, BlobUploader, VolumeTransport};

use recall_state::{LeaseRecallState, LeaseTarget};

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

/// Result returned by [`SharedVolumeMount::commit`] after flushing all local state and
/// committing a content-addressed volume snapshot.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct VolumeCommitResult {
    pub snapshot_id: SnapshotId,
    pub snapshot_root: BlobId,
    pub tree_version: u64,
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
    /// When `true`, mount is strictly read-only (all mutating operations fail with
    /// `PermissionDenied` / `EROFS`). Automatically set when `snapshot_root` is `Some`.
    pub read_only: bool,
    /// When `Some`, pins this mount to an immutable content-addressed volume snapshot root
    /// via `OpenSnapshotSession`.
    pub snapshot_root: Option<BlobId>,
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
            read_only: false,
            snapshot_root: None,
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

    pub const fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Pin this mount to an immutable volume snapshot root (implies `read_only = true`).
    pub const fn with_snapshot_root(mut self, snapshot_root: BlobId) -> Self {
        self.snapshot_root = Some(snapshot_root);
        self.read_only = true;
        self
    }

    /// Returns `true` if this mount is read-only (either explicitly or via `snapshot_root`).
    pub const fn is_read_only(&self) -> bool {
        self.read_only || self.snapshot_root.is_some()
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
    /// Generation counter + condvar signaled when a lease is acquired or when
    /// `wake_recall_waiter` is called so `wait_and_handle_recalls` wakes without polling.
    lease_wait_gen: Mutex<u64>,
    lease_acquired_cv: Condvar,
}

impl<T: VolumeTransport, U: BlobUploader, R: BlobReader> SharedVolumeMount<T, U, R> {
    /// Mount a shared volume by opening a fresh metadata session with the service.
    pub fn mount(
        mut config: MountConfig,
        transport: T,
        uploader: U,
        reader: R,
    ) -> Result<Self, VolumeClientError> {
        let session = if let Some(snapshot_root) = config.snapshot_root {
            config.read_only = true;
            VolumeSession::open_snapshot(
                config.volume_id,
                config.job_id,
                config.placement_epoch,
                snapshot_root,
                transport,
                config.max_reconnect_retries,
            )?
        } else {
            let (session, _revoked) = VolumeSession::open_with_retries(
                config.volume_id,
                config.job_id,
                config.placement_epoch,
                Vec::new(),
                transport,
                config.max_reconnect_retries,
            )?;
            session
        };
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
            lease_wait_gen: Mutex::new(0),
            lease_acquired_cv: Condvar::new(),
        })
    }

    /// Return the mount's immutable configuration.
    pub const fn config(&self) -> MountConfig {
        self.config
    }

    /// Returns `true` if this mount is read-only (including pinned snapshot mounts).
    pub const fn is_read_only(&self) -> bool {
        self.config.is_read_only()
    }

    /// Return an error if this mount is read-only.
    #[inline]
    pub(super) fn ensure_writable(&self) -> Result<(), VolumeClientError> {
        if self.config.is_read_only() {
            return Err(VolumeClientError::PermissionDenied(
                "read-only volume mount".into(),
            ));
        }
        Ok(())
    }

    /// Signal the local recall waiter condvar (e.g., after acquiring a lease or on teardown).
    pub(super) fn notify_lease_waiter(&self) {
        let mut generation = self
            .lease_wait_gen
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *generation = generation.wrapping_add(1);
        self.lease_acquired_cv.notify_all();
    }

    /// Wake any thread currently parked inside [`Self::wait_and_handle_recalls`] so teardown
    /// or pause returns cleanly without waiting for the long-poll timeout.
    pub fn wake_recall_waiter(&self) {
        self.notify_lease_waiter();
    }

    /// Flush all dirty extents and pending directory batches, release active leases, and
    /// commit a content-addressed volume snapshot (`#1380`).
    ///
    /// Refuses read-only and snapshot mounts with [`VolumeClientError::PermissionDenied`].
    pub fn commit(&self) -> Result<VolumeCommitResult, VolumeClientError> {
        self.ensure_writable()?;
        let _ = self.sync_mount()?;
        self.release_all_leases_for_stop()?;
        let resp = self.rpc(VolumeRequest::SnapshotVolume {
            volume_id: self.config.volume_id,
            quiesce: true,
        })?;
        match resp {
            VolumeResponse::Snapshot {
                snapshot_id,
                root_blob,
                log_index,
            } => Ok(VolumeCommitResult {
                snapshot_id,
                snapshot_root: root_blob,
                tree_version: log_index,
            }),
            _ => Err(VolumeClientError::UnexpectedResponse("Snapshot")),
        }
    }

    /// Refresh local clean metadata caches (`#1380` Modal-compatible `reload()` contract).
    ///
    /// Live shared writes are already visible on close-to-open; `reload()` evicts clean,
    /// unleased, unreferenced cache entries so subsequent lookups and opens observe the
    /// latest remote state immediately.
    pub fn reload(&self) -> Result<(), VolumeClientError> {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.inodes.retain(|_, entry| {
            entry.open_read_handles > 0
                || entry.open_write_handles > 0
                || entry.writable_shared_mmaps > 0
                || entry.lease.is_some()
                || entry.created_under_dir_lease.is_some()
                || entry.needs_publish()
                || !entry.local_locks.is_empty()
        });
        Ok(())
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
}

pub(super) fn now_unix_ms() -> u64 {
    SystemClock.now_unix_ms()
}

pub(super) fn placeholder_regular_attr(inode: InodeId) -> InodeAttr {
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
