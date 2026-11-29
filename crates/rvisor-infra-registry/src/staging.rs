//! Two-tier sweep-to-staging garbage collection (`Issue #62` evaluation candidate).
//!
//! Instead of deleting unreferenced blobs directly out of the main tier (which on an
//! unversioned object store requires pre-upload registry reservations, per-blob stripe locks,
//! and mark-epoch leases to avoid racing with concurrent dedupe/re-upload), this collector
//! sweeps unreferenced blobs from `main` into a `staging` tier first:
//!
//! 1. **Phase 1 (Condemn `main -> staging`):** Every unmarked blob in `main` (optionally
//!    filtered by a short `condemn_grace_ms` freshness filter to avoid churning in-flight
//!    uploads) is moved from `main` to `staging`. On local filesystems this is an atomic
//!    `rename(2)` plus `mtime` update; on generic object stores (`StoreStagingTier`) it writes
//!    `staging.put(id, bytes)` strictly **before** calling `main.delete(id, ver)`. Nothing is
//!    permanently deleted in Phase 1.
//! 2. **Reader-observable, reversible condemnation ([`StagingBlobStore`]):** Reads (`get`,
//!    `get_range`, `head`) check `main` first (zero overhead on hot hits). On a miss in `main`,
//!    they check `staging`. Finding a blob only in `staging` proves somebody still wants it:
//!    the blob is resurrected back to `main` (`main.put` strictly before optional
//!    `staging.delete`, or atomic `rename(2)` locally) and returned to the caller.
//! 3. **Phase 2 (Purge `staging`):** Only an unmarked blob absent from `main` that has sat in
//!    `staging` untouched for longer than `staging_grace_ms` is permanently deleted.
//!
//! # Why a Registry-Only Tombstone Table Is Insufficient
//!
//! Marking blobs logically condemned inside `ManifestRegistry` would *not* give
//! reader-observable condemnation without placing the registry on every blob read path,
//! violating the control/data plane split where `rvisor-worker-pager` reads directly from
//! `BlobStore` / S3 with zero registry RPCs. Moving condemned blobs out of `main` into
//! `staging` makes condemnation observable and reversible directly at the blob store with
//! zero registry RPCs on hot reads, uploads, or sweeps.
//!
//! # Phase 2 Final-Delete Safety & Remaining Stall Bound
//!
//! To prevent the unversioned dedupe-vs-delete race from simply reappearing one tier down at
//! Phase 2's final `staging.delete`, Phase 2 enforces six ordered checks for every blob in
//! `staging`:
//!
//! 1. **Marked check (`mark.marked.contains(&id)`):** Never delete a marked blob; if absent
//!    from `main`, resurrect it back to `main` (and clean up only the stale `staging` copy).
//! 2. **Same-cycle guard:** Skip any blob condemned during Phase 1 of the current sweep.
//! 3. **Known-in-main check:** If Phase 1's `main.list` already observed `id` surviving in
//!    `main`, delete only the stale duplicate in `staging` (not counted as permanent purge).
//! 4. **Staging grace window:** Keep `id` in `staging` while
//!    `staging_meta.last_written_unix_ms + staging_grace_ms >= mark.mark_start_ms`.
//! 5. **Final `main.head` double-check:** Right before permanent deletion, re-check
//!    `main.head(&id)`; if `Some(_)`, the blob was concurrently resurrected or re-uploaded
//!    to `main`, so only the stale `staging` duplicate is removed.
//! 6. **Write-before-return resurrection + versioned staging delete:** Every resurrection
//!    completes `main.put` (or atomic `rename`) *before* returning success to the caller, so
//!    even an unversioned `staging.delete` running immediately after `staging.get` leaves the
//!    blob durable in `main`.
//!
//! **Remaining stall bound:** The staging tier eliminates pre-upload registry reservations,
//! per-blob stripe locks, and `MarkLease` state on unversioned stores, **but does not remove
//! all timing assumptions**. If an uploader observes a blob in `main` (or puts it to `main`
//! and a concurrent Phase 1 condemns it to `staging`), the uploader must still publish its
//! referencing root within `max_commit_time_ms` such that:
//!
//! ```text
//! staging_grace_ms > freshness_window_f_ms + max_commit_time_ms + clock_slack_ms
//! ```
//!
//! Otherwise Phase 2 can permanently purge the staged blob before the stalled uploader
//! publishes its root. [`StoreStagingTier::new`] defaults to lazy staging cleanup
//! (`delete_staging_on_resurrect = false`), deferring stale `staging` duplicate removal to
//! Phase 2 so a resurrecting reader/uploader never deletes from `staging` mid-flight (closing
//! both the unversioned resurrect-stall delete race and cross-node concurrent-reader 404
//! races). If eager staging deletion (`delete_staging_on_resurrect = true`) is explicitly
//! enabled on a [`StoreStagingTier`], it passes the staging entry's captured `version_id` on
//! versioned stores; on unversioned stores (`version_id = None`), callers must additionally
//! ensure `condemn_grace_ms > max_resurrect_cleanup_stall_ms`, and cross-node readers that do
//! not share an in-process `migration_epoch` may see a transient 404 unless they retry `main`
//! once.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, IndexEnvelope, LocalDirStore, S3Store,
    hex_encode,
};

use crate::clock::{Clock, SystemClock};
use crate::error::{DanglingReason, DanglingRef, RegistryError};
use crate::family::FamilyRegistry;
use crate::gc::{GarbageCollector, GcReport};
use crate::registry::ManifestRegistry;
use crate::roots::{LiveRootSource, VolumeRootSource};

/// Maximum retry attempts in [`StagingBlobStore`] lookup methods when `migration_epoch`
/// advances concurrently mid-lookup.
const MAX_MIGRATION_RETRIES: usize = 4;

/// Common summary across garbage-collection strategies for comparison and control-plane wiring.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollectionSummary {
    pub mark_start_ms: u64,
    pub root_count: usize,
    pub marked_count: usize,
    pub scanned_main_count: usize,
    pub scanned_staging_count: usize,
    pub condemned_count: usize,
    pub condemned_bytes: u64,
    pub reclaimed_count: usize,
    pub reclaimed_bytes: u64,
    pub resurrected_count: usize,
    pub dangling_refs: Vec<DanglingRef>,
}

/// Shared collector interface implemented by both [`GarbageCollector`] and
/// [`StagingGarbageCollector`].
pub trait BlobCollector: Send + Sync {
    /// Run a complete fail-closed collection cycle and return a normalized [`CollectionSummary`].
    fn collect_summary(&self) -> Result<CollectionSummary, RegistryError>;
}

impl From<GcReport> for CollectionSummary {
    fn from(r: GcReport) -> Self {
        Self {
            mark_start_ms: r.mark_start_ms,
            root_count: r.root_count,
            marked_count: r.marked_count,
            scanned_main_count: r.scanned_count,
            scanned_staging_count: 0,
            condemned_count: 0,
            condemned_bytes: 0,
            reclaimed_count: r.deleted_count,
            reclaimed_bytes: r.deleted_bytes,
            resurrected_count: 0,
            dangling_refs: r.dangling_refs,
        }
    }
}

impl BlobCollector for GarbageCollector {
    fn collect_summary(&self) -> Result<CollectionSummary, RegistryError> {
        self.collect().map(CollectionSummary::from)
    }
}

/// Outcome of moving a single unmarked blob from `main` to `staging`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CondemnOutcome {
    /// Moved from `main` to `staging`.
    Condemned { bytes: u64 },
    /// A concurrent rewrite of `main` changed its version before deletion; blob stays in `main`.
    VersionRace,
    /// Blob was already absent from `main`.
    AlreadyAbsent,
}

/// Outcome of resurrecting a blob from `staging` back into `main`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResurrectOutcome {
    /// Found in `staging` and promoted back into `main`.
    Resurrected { main_meta: BlobMeta },
    /// Already present in `main` (e.g. concurrent resurrection or re-upload).
    AlreadyInMain { main_meta: BlobMeta },
    /// Absent from `staging` (and `main`).
    NotInStaging,
}

/// Two-tier storage abstraction separating active blobs (`main`) from condemned blobs
/// awaiting grace-period expiry (`staging`).
pub trait StagingTier: Send + Sync {
    /// Primary active blob tier.
    fn main_store(&self) -> &dyn BlobStore;

    /// Staging tier holding condemned blobs pending grace-period expiry.
    fn staging_store(&self) -> &dyn BlobStore;

    /// Move `id` from `main` to `staging` without ever leaving an empty gap where `id` is
    /// absent from both tiers.
    ///
    /// Implementations backed by server-side copy protocols whose response omits object length
    /// (such as S3 `CopyObject` in [`S3StagingTier`]) may return
    /// `CondemnOutcome::Condemned { bytes: 0 }` to avoid an extra paid `HEAD` RPC; callers
    /// requiring byte counts should consult prior `list()` metadata (as
    /// [`StagingGarbageCollector::sweep_phase1_condemn`] does).
    fn condemn(
        &self,
        id: &BlobId,
        expected_main_version: Option<&str>,
    ) -> Result<CondemnOutcome, BlobError>;

    /// Promote `id` from `staging` back to `main`, ensuring `main` is durable before any
    /// removal from `staging` and before returning.
    ///
    /// Implementations backed by server-side copy protocols whose response omits object length
    /// (such as S3 `CopyObject` in [`S3StagingTier`]) may return `main_meta.size == 0` to keep
    /// resurrection to a single RPC; callers needing exact object byte length should use prior
    /// `list()` metadata or issue an explicit `main_store().head(id)`.
    fn resurrect(&self, id: &BlobId) -> Result<ResurrectOutcome, BlobError>;

    /// Read `id` from `staging` and promote it back to `main`, returning `Ok(None)` if absent
    /// from `staging`.
    fn resurrect_and_get(&self, id: &BlobId) -> Result<Option<Vec<u8>>, BlobError>;

    /// Read `[offset, offset + len)` of `id` from `staging` and promote `id` back to `main`,
    /// returning `Ok(None)` if absent from `staging`.
    fn resurrect_and_get_range(
        &self,
        id: &BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>, BlobError>;

    /// Monotonic counter incremented whenever a blob is removed from `staging` during
    /// resurrection or duplicate cleanup, allowing concurrent [`StagingBlobStore`] readers
    /// to detect mid-lookup migrations and retry `main` without paying a 3rd lookup on true
    /// 404 misses.
    fn migration_epoch(&self) -> u64;

    /// Notify readers that a stale `staging` entry is about to be removed while its copy
    /// exists in `main`.
    fn notify_staging_removed(&self);

    /// Returns `true` if [`Self::resurrect`] already removes the `staging` entry when it
    /// succeeds (avoiding a redundant `staging.head` check in Phase 2).
    fn cleans_staging_on_resurrect(&self) -> bool {
        true
    }
}

// -----------------------------------------------------------------------------
// LocalStagingTier (same-filesystem atomic rename fast-path)
// -----------------------------------------------------------------------------

/// Local filesystem [`StagingTier`] backed by two [`LocalDirStore`] roots on the same
/// filesystem.
///
/// Uses atomic `fs::rename` plus `File::set_modified` (updating `mtime` to the current
/// [`Clock`] timestamp so the staging grace period begins at condemnation time) for
/// zero-copy `condemn` and `resurrect`. Automatically falls back to copy-before-delete if
/// `rename(2)` returns `EXDEV` (`ErrorKind::CrossesDevices`).
pub struct LocalStagingTier {
    main: Arc<LocalDirStore>,
    staging: Arc<LocalDirStore>,
    clock: Arc<dyn Clock>,
    migration_epoch: AtomicU64,
}

impl std::fmt::Debug for LocalStagingTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalStagingTier")
            .field("main_root", &self.main.root())
            .field("staging_root", &self.staging.root())
            .finish()
    }
}

impl LocalStagingTier {
    /// Construct a [`LocalStagingTier`] using [`SystemClock`] for staging `mtime` stamps.
    pub fn new(main: Arc<LocalDirStore>, staging: Arc<LocalDirStore>) -> Self {
        Self::with_clock(main, staging, Arc::new(SystemClock))
    }

    /// Construct a [`LocalStagingTier`] with an injectable [`Clock`] (e.g. [`crate::ManualClock`]
    /// for deterministic time-travel tests).
    pub fn with_clock(
        main: Arc<LocalDirStore>,
        staging: Arc<LocalDirStore>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            main,
            staging,
            clock,
            migration_epoch: AtomicU64::new(0),
        }
    }

    /// Return the underlying main [`LocalDirStore`].
    pub fn main_dir(&self) -> &Arc<LocalDirStore> {
        &self.main
    }

    /// Return the underlying staging [`LocalDirStore`].
    pub fn staging_dir(&self) -> &Arc<LocalDirStore> {
        &self.staging
    }
}

impl StagingTier for LocalStagingTier {
    fn main_store(&self) -> &dyn BlobStore {
        &*self.main
    }

    fn staging_store(&self) -> &dyn BlobStore {
        &*self.staging
    }

    /// Move `id` from `main` to `staging` using atomic `fs::rename` plus `mtime` stamping and
    /// migrating any `<root>/lm/<class>-<hex>.lm` leaf-manifest sidecar.
    ///
    /// # Concurrency Note (Version-Check TOCTOU)
    /// Between verifying `expected_main_version` via `main.head(id)` and executing
    /// `fs::rename(&main_path, &staging_path)`, a concurrent `LocalDirStore::put` of the same
    /// content-addressed `BlobId` can replace `main_path`. In that window `fs::rename` moves the
    /// newly written file atomically into `staging` (preserving exact bytes and stamping
    /// `staging`'s `mtime` to `now_ms`), which is lossless (classified as `Condemned` rather than
    /// `VersionRace`, at worst triggering one extra resurrection on next read).
    fn condemn(
        &self,
        id: &BlobId,
        expected_main_version: Option<&str>,
    ) -> Result<CondemnOutcome, BlobError> {
        let main_path = self.main.blob_path(id)?;
        let staging_path = self.staging.blob_path(id)?;

        let size = if let Some(expected) = expected_main_version {
            let Some(meta) = self.main.head(id)? else {
                return Ok(CondemnOutcome::AlreadyAbsent);
            };
            if meta.version_id.as_deref() != Some(expected) {
                return Ok(CondemnOutcome::VersionRace);
            }
            meta.size
        } else {
            match fs::metadata(&main_path) {
                Ok(m) => m.len(),
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    return Ok(CondemnOutcome::AlreadyAbsent);
                }
                Err(e) => return Err(BlobError::Io(e)),
            }
        };

        let now_ms = self.clock.now_unix_ms();
        match fs::rename(&main_path, &staging_path) {
            Ok(()) => {
                // POSIX rename(2) preserves the file's mtime; stamp the staging entry with
                // condemnation time so Phase 2 enforces the full staging_grace_ms window.
                // Ignore ONLY NotFound (benign concurrent resurrect back to main); propagate
                // any other error and restore staging -> main so an unstamped blob never
                // bypasses staging_grace_ms.
                if let Err(e) = touch_file_mtime(&staging_path, now_ms)
                    && e.kind() != ErrorKind::NotFound
                {
                    let _ = fs::rename(&staging_path, &main_path);
                    return Err(BlobError::Io(e));
                }
                move_leaf_manifest_sidecar(self.main.root(), self.staging.root(), id)?;
                Ok(CondemnOutcome::Condemned { bytes: size })
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(CondemnOutcome::AlreadyAbsent),
            Err(e) if e.kind() == ErrorKind::CrossesDevices => {
                // Cross-device fallback: write staging strictly BEFORE deleting main.
                // Do NOT touch staging_path mtime before main.delete succeeds, because
                // altering mtime_ns invalidates `staged_meta.version_id` used to clean up
                // on a VersionMismatch race.
                let bytes = match self.main.get(id) {
                    Ok(b) => b,
                    Err(BlobError::NotFound(_)) => return Ok(CondemnOutcome::AlreadyAbsent),
                    Err(err) => return Err(err),
                };
                let staged_meta = self.staging.put(id, &bytes)?;
                copy_leaf_manifest_sidecar(self.main.root(), self.staging.root(), id)?;
                match self.main.delete(id, expected_main_version) {
                    Ok(true) => {
                        if let Err(e) = touch_file_mtime(&staging_path, now_ms)
                            && e.kind() != ErrorKind::NotFound
                        {
                            return Err(BlobError::Io(e));
                        }
                        Ok(CondemnOutcome::Condemned {
                            bytes: bytes.len() as u64,
                        })
                    }
                    Ok(false) => Ok(CondemnOutcome::AlreadyAbsent),
                    Err(BlobError::VersionMismatch { .. }) => {
                        let _ = self.staging.delete(id, staged_meta.version_id.as_deref());
                        Ok(CondemnOutcome::VersionRace)
                    }
                    Err(err) => Err(err),
                }
            }
            Err(e) => Err(BlobError::Io(e)),
        }
    }

    fn resurrect(&self, id: &BlobId) -> Result<ResurrectOutcome, BlobError> {
        let main_path = self.main.blob_path(id)?;
        let staging_path = self.staging.blob_path(id)?;

        // Only bump `migration_epoch` when a blob is actually moved out of `staging` (not on
        // `NotFound`), so true 404 misses do not trigger a redundant retry pass.
        match fs::rename(&staging_path, &main_path) {
            Ok(()) => {
                self.migration_epoch.fetch_add(1, Ordering::SeqCst);
                let now_ms = self.clock.now_unix_ms();
                let touched_meta = touch_file_mtime(&main_path, now_ms).ok();
                let _ = move_leaf_manifest_sidecar(self.staging.root(), self.main.root(), id);
                if let Some(meta) = self.main.head(id)? {
                    return Ok(ResurrectOutcome::Resurrected { main_meta: meta });
                }
                if let Some(meta) = self.staging.head(id)? {
                    return Ok(ResurrectOutcome::Resurrected { main_meta: meta });
                }
                let size = touched_meta.map_or(0, |m| m.len());
                Ok(ResurrectOutcome::Resurrected {
                    main_meta: BlobMeta {
                        size,
                        last_written_unix_ms: now_ms,
                        version_id: None,
                    },
                })
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if let Some(meta) = self.main.head(id)? {
                    Ok(ResurrectOutcome::AlreadyInMain { main_meta: meta })
                } else {
                    Ok(ResurrectOutcome::NotInStaging)
                }
            }
            Err(e) if e.kind() == ErrorKind::CrossesDevices => {
                // Capture staging's version_id before copying so conditional staging.delete
                // never wipes a newer re-condemned copy on versioned local stores.
                let staging_ver = self.staging.head(id)?.and_then(|m| m.version_id);
                let bytes = match self.staging.get(id) {
                    Ok(b) => b,
                    Err(BlobError::NotFound(_)) => {
                        return if let Some(meta) = self.main.head(id)? {
                            Ok(ResurrectOutcome::AlreadyInMain { main_meta: meta })
                        } else {
                            Ok(ResurrectOutcome::NotInStaging)
                        };
                    }
                    Err(err) => return Err(err),
                };
                let now_ms = self.clock.now_unix_ms();
                let meta = self.main.put(id, &bytes)?;
                let _ = touch_file_mtime(&main_path, now_ms);
                let _ = copy_leaf_manifest_sidecar(self.staging.root(), self.main.root(), id);
                self.migration_epoch.fetch_add(1, Ordering::SeqCst);
                let _ = self.staging.delete(id, staging_ver.as_deref());
                let fresh_meta = self.main.head(id)?.unwrap_or(meta);
                Ok(ResurrectOutcome::Resurrected {
                    main_meta: fresh_meta,
                })
            }
            Err(e) => Err(BlobError::Io(e)),
        }
    }

    fn resurrect_and_get(&self, id: &BlobId) -> Result<Option<Vec<u8>>, BlobError> {
        match self.resurrect(id)? {
            ResurrectOutcome::NotInStaging => Ok(None),
            ResurrectOutcome::Resurrected { .. } | ResurrectOutcome::AlreadyInMain { .. } => {
                match self.main.get(id) {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(BlobError::NotFound(_)) => match self.staging.get(id) {
                        Ok(bytes) => Ok(Some(bytes)),
                        Err(BlobError::NotFound(_)) => Ok(None),
                        Err(err) => Err(err),
                    },
                    Err(err) => Err(err),
                }
            }
        }
    }

    fn resurrect_and_get_range(
        &self,
        id: &BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>, BlobError> {
        match self.resurrect(id)? {
            ResurrectOutcome::NotInStaging => Ok(None),
            ResurrectOutcome::Resurrected { .. } | ResurrectOutcome::AlreadyInMain { .. } => {
                match self.main.get_range(id, offset, len) {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(BlobError::NotFound(_)) => match self.staging.get_range(id, offset, len) {
                        Ok(bytes) => Ok(Some(bytes)),
                        Err(BlobError::NotFound(_)) => Ok(None),
                        Err(err) => Err(err),
                    },
                    Err(err) => Err(err),
                }
            }
        }
    }

    fn migration_epoch(&self) -> u64 {
        self.migration_epoch.load(Ordering::SeqCst)
    }

    fn notify_staging_removed(&self) {
        self.migration_epoch.fetch_add(1, Ordering::SeqCst);
    }
}

// -----------------------------------------------------------------------------
// StoreStagingTier<M, S> (generic object-store copy+delete)
// -----------------------------------------------------------------------------

/// Generic [`StagingTier`] over any pair of [`BlobStore`] implementations (such as two
/// [`rvisor_blob::S3Store`] prefixes/buckets, versioned or unversioned).
///
/// Enforces strict write-before-delete ordering in both directions:
/// - `condemn`: `staging.put(id, bytes)` strictly **before** `main.delete(id, expected_ver)`.
/// - `resurrect`: `main.put(id, bytes)` strictly **before** optional version-checked
///   `staging.delete(id, staging_ver)`.
///
/// Defaults to **lazy staging cleanup** (`delete_staging_on_resurrect = false`), deferring
/// removal of stale `staging` duplicates to GC Phase 2. This avoids both the resurrect-stall
/// delete race on unversioned stores and cross-node concurrent-reader 404 races during
/// `staging_grace_ms`, while eliminating extra `HEAD`/`DELETE` round-trips on S3 resurrections.
pub struct StoreStagingTier<M: BlobStore, S: BlobStore> {
    main: Arc<M>,
    staging: Arc<S>,
    delete_staging_on_resurrect: bool,
    migration_epoch: AtomicU64,
}

impl<M: BlobStore, S: BlobStore> std::fmt::Debug for StoreStagingTier<M, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreStagingTier")
            .field(
                "delete_staging_on_resurrect",
                &self.delete_staging_on_resurrect,
            )
            .finish()
    }
}

impl<M: BlobStore, S: BlobStore> StoreStagingTier<M, S> {
    /// Construct a [`StoreStagingTier`] using the safe default of lazy staging cleanup
    /// (`delete_staging_on_resurrect = false`), letting GC Phase 2 remove stale duplicates
    /// from `staging`.
    pub fn new(main: Arc<M>, staging: Arc<S>) -> Self {
        Self::with_eager_staging_delete(main, staging, false)
    }

    /// Construct a [`StoreStagingTier`] with explicit control over whether `resurrect`
    /// deletes the stale `staging` copy immediately (`true`) or defers cleanup to Phase 2
    /// (`false`, recommended default).
    ///
    /// # Eager-Delete Caveats (`delete_staging_on_resurrect = true`)
    /// - On versioned stores, `resurrect` captures `staging`'s `version_id` via `staging.head`
    ///   before reading/deleting so a stalled resurrector cannot delete a newer re-condemned
    ///   version.
    /// - On unversioned stores (`version_id = None`), callers enabling eager delete must keep
    ///   `condemn_grace_ms > max_resurrect_cleanup_stall_ms` so a stalled resurrector cannot
    ///   delete a subsequently re-condemned copy.
    /// - Across multiple nodes that do not share an in-process `migration_epoch`, eager delete
    ///   can expose a concurrent reader between its `main` miss and `staging` check to a
    ///   transient `NotFound` unless it retries `main` once.
    pub fn with_eager_staging_delete(
        main: Arc<M>,
        staging: Arc<S>,
        delete_staging_on_resurrect: bool,
    ) -> Self {
        Self {
            main,
            staging,
            delete_staging_on_resurrect,
            migration_epoch: AtomicU64::new(0),
        }
    }

    /// Returns whether `resurrect` eagerly removes the stale copy in `staging`.
    pub fn delete_staging_on_resurrect(&self) -> bool {
        self.delete_staging_on_resurrect
    }

    /// Return the underlying main store handle.
    pub fn main_arc(&self) -> &Arc<M> {
        &self.main
    }

    /// Return the underlying staging store handle.
    pub fn staging_arc(&self) -> &Arc<S> {
        &self.staging
    }
}

impl<M: BlobStore, S: BlobStore> StagingTier for StoreStagingTier<M, S> {
    fn main_store(&self) -> &dyn BlobStore {
        &*self.main
    }

    fn staging_store(&self) -> &dyn BlobStore {
        &*self.staging
    }

    fn condemn(
        &self,
        id: &BlobId,
        expected_main_version: Option<&str>,
    ) -> Result<CondemnOutcome, BlobError> {
        let bytes = match self.main.get(id) {
            Ok(b) => b,
            Err(BlobError::NotFound(_)) => return Ok(CondemnOutcome::AlreadyAbsent),
            Err(err) => return Err(err),
        };

        // Write to staging STRICTLY BEFORE deleting from main so there is never an instant
        // where the blob is absent from both tiers.
        let staged_meta = self.staging.put(id, &bytes)?;

        match self.main.delete(id, expected_main_version) {
            Ok(true) => Ok(CondemnOutcome::Condemned {
                bytes: bytes.len() as u64,
            }),
            Ok(false) => Ok(CondemnOutcome::AlreadyAbsent),
            Err(BlobError::VersionMismatch { .. }) => {
                // Concurrent rewrite refreshed `main`: remove redundant copy we just staged.
                let _ = self.staging.delete(id, staged_meta.version_id.as_deref());
                Ok(CondemnOutcome::VersionRace)
            }
            Err(err) => Err(err),
        }
    }

    fn resurrect(&self, id: &BlobId) -> Result<ResurrectOutcome, BlobError> {
        let staging_ver = if self.delete_staging_on_resurrect {
            let Some(meta) = self.staging.head(id)? else {
                return Ok(ResurrectOutcome::NotInStaging);
            };
            meta.version_id
        } else {
            None
        };

        let bytes = match self.staging.get(id) {
            Ok(b) => b,
            Err(BlobError::NotFound(_)) => return Ok(ResurrectOutcome::NotInStaging),
            Err(err) => return Err(err),
        };

        // Write back to main STRICTLY BEFORE deleting from staging (and before returning to
        // caller) so even a concurrent Phase 2 staging.delete leaves `main` durable.
        let main_meta = self.main.put(id, &bytes)?;

        if self.delete_staging_on_resurrect {
            self.migration_epoch.fetch_add(1, Ordering::SeqCst);
            let _ = self.staging.delete(id, staging_ver.as_deref());
        }

        Ok(ResurrectOutcome::Resurrected { main_meta })
    }

    fn resurrect_and_get(&self, id: &BlobId) -> Result<Option<Vec<u8>>, BlobError> {
        let staging_ver = if self.delete_staging_on_resurrect {
            let Some(meta) = self.staging.head(id)? else {
                return Ok(None);
            };
            meta.version_id
        } else {
            None
        };

        let bytes = match self.staging.get(id) {
            Ok(b) => b,
            Err(BlobError::NotFound(_)) => return Ok(None),
            Err(err) => return Err(err),
        };

        let _ = self.main.put(id, &bytes)?;

        if self.delete_staging_on_resurrect {
            self.migration_epoch.fetch_add(1, Ordering::SeqCst);
            let _ = self.staging.delete(id, staging_ver.as_deref());
        }

        Ok(Some(bytes))
    }

    fn resurrect_and_get_range(
        &self,
        id: &BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>, BlobError> {
        let Some(bytes) = self.resurrect_and_get(id)? else {
            return Ok(None);
        };
        let total = bytes.len() as u64;
        let len_u64 = len as u64;
        let end = offset.checked_add(len_u64).ok_or(BlobError::OutOfBounds {
            offset,
            len: len_u64,
            total,
        })?;
        if end > total {
            return Err(BlobError::OutOfBounds {
                offset,
                len: len_u64,
                total,
            });
        }
        Ok(Some(bytes[offset as usize..end as usize].to_vec()))
    }

    fn migration_epoch(&self) -> u64 {
        self.migration_epoch.load(Ordering::SeqCst)
    }

    fn notify_staging_removed(&self) {
        self.migration_epoch.fetch_add(1, Ordering::SeqCst);
    }

    fn cleans_staging_on_resurrect(&self) -> bool {
        self.delete_staging_on_resurrect
    }
}

// -----------------------------------------------------------------------------
// S3StagingTier (server-side S3 CopyObject — zero client payload transfer)
// -----------------------------------------------------------------------------

/// S3-native [`StagingTier`] backed by two [`S3Store`] handles (for example two prefixes
/// `main/` and `staging/` in one bucket, or two separate buckets) using server-side S3
/// `CopyObject` (`PUT` + `x-amz-copy-source`) so **zero blob payload bytes traverse the client**
/// during `condemn` or `resurrect`.
///
/// Enforces the same durability and safety invariants as [`StoreStagingTier`]:
/// - `condemn`: server-side `staging.copy_blob_from(&self.main, id)` completes durably strictly
///   **before** `main.delete(id, expected_main_version)`. On [`BlobError::VersionMismatch`],
///   cleans up the redundant copy just created in `staging` and returns
///   [`CondemnOutcome::VersionRace`].
/// - `resurrect`: server-side `main.copy_blob_from(&self.staging, id)` completes durably
///   strictly **before** returning (and before optional version-checked `staging.delete`).
/// - `resurrect_and_get_range`: promotes via server-side `CopyObject` and fetches ONLY the
///   requested byte range from `main` (avoiding full-blob client downloads on range reads).
/// - Defaults to lazy staging cleanup (`delete_staging_on_resurrect = false`).
///
/// # Intentional `size == 0` Metadata Contract
/// S3 `<CopyObjectResult>` XML responses omit object byte length. To preserve the 1-RPC
/// server-side copy contract without paying an extra `HEAD` round-trip, [`Self::condemn`]
/// returns `CondemnOutcome::Condemned { bytes: 0 }` and [`Self::resurrect`] returns
/// `BlobMeta { size: 0, .. }`. Callers requiring exact byte counts should use prior `list()`
/// metadata (as [`StagingGarbageCollector::sweep_phase1_condemn`] does) or call
/// `main_store().head(id)` explicitly.
pub struct S3StagingTier {
    main: Arc<S3Store>,
    staging: Arc<S3Store>,
    delete_staging_on_resurrect: bool,
    migration_epoch: AtomicU64,
}

impl std::fmt::Debug for S3StagingTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3StagingTier")
            .field("main_bucket", &self.main.config().bucket)
            .field("main_prefix", &self.main.prefix())
            .field("staging_bucket", &self.staging.config().bucket)
            .field("staging_prefix", &self.staging.prefix())
            .field(
                "delete_staging_on_resurrect",
                &self.delete_staging_on_resurrect,
            )
            .finish()
    }
}

impl S3StagingTier {
    /// Construct an [`S3StagingTier`] using the safe default of lazy staging cleanup
    /// (`delete_staging_on_resurrect = false`).
    pub fn new(main: Arc<S3Store>, staging: Arc<S3Store>) -> Self {
        Self::with_eager_staging_delete(main, staging, false)
    }

    /// Construct an [`S3StagingTier`] with explicit control over eager vs lazy staging cleanup.
    pub fn with_eager_staging_delete(
        main: Arc<S3Store>,
        staging: Arc<S3Store>,
        delete_staging_on_resurrect: bool,
    ) -> Self {
        Self {
            main,
            staging,
            delete_staging_on_resurrect,
            migration_epoch: AtomicU64::new(0),
        }
    }

    /// Returns whether `resurrect` eagerly removes the stale copy in `staging`.
    pub fn delete_staging_on_resurrect(&self) -> bool {
        self.delete_staging_on_resurrect
    }

    /// Return the underlying main [`S3Store`].
    pub fn main_s3(&self) -> &Arc<S3Store> {
        &self.main
    }

    /// Return the underlying staging [`S3Store`].
    pub fn staging_s3(&self) -> &Arc<S3Store> {
        &self.staging
    }

    /// Build an S3 Bucket Lifecycle XML document expiring objects under `prefix` after `days`
    /// (and optionally expiring noncurrent versions after `noncurrent_days`).
    pub fn staging_expiration_lifecycle_xml(
        rule_id: &str,
        prefix: &str,
        days: u32,
        noncurrent_days: Option<u32>,
    ) -> String {
        let escaped_id = escape_xml_text(rule_id);
        let escaped_prefix = escape_xml_text(prefix);
        let noncurrent = match noncurrent_days {
            Some(n) if n > 0 => format!(
                "<NoncurrentVersionExpiration><NoncurrentDays>{n}</NoncurrentDays></NoncurrentVersionExpiration>"
            ),
            _ => String::new(),
        };
        format!(
            "<LifecycleConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
<Rule>\
<ID>{escaped_id}</ID>\
<Filter><Prefix>{escaped_prefix}</Prefix></Filter>\
<Status>Enabled</Status>\
<Expiration><Days>{days}</Days></Expiration>\
{noncurrent}\
</Rule>\
</LifecycleConfiguration>"
        )
    }

    /// Install an S3 Bucket Lifecycle expiration rule targeting `self.staging.prefix()` on the
    /// staging bucket via `PUT /<bucket>?lifecycle`, returning the installed XML.
    pub fn install_staging_expiration_lifecycle(
        &self,
        rule_id: &str,
        days: u32,
        noncurrent_days: Option<u32>,
    ) -> Result<String, BlobError> {
        if days == 0 {
            return Err(BlobError::InvalidConfig(
                "S3 lifecycle Expiration Days must be >= 1".into(),
            ));
        }
        let xml = Self::staging_expiration_lifecycle_xml(
            rule_id,
            self.staging.prefix(),
            days,
            noncurrent_days,
        );
        self.staging.put_bucket_lifecycle(&xml)?;
        Ok(xml)
    }
}

impl StagingTier for S3StagingTier {
    fn main_store(&self) -> &dyn BlobStore {
        &*self.main
    }

    fn staging_store(&self) -> &dyn BlobStore {
        &*self.staging
    }

    /// Condemn `id` via 1-RPC server-side `CopyObject` (`staging.copy_blob_from(&self.main, id)`)
    /// followed by `main.delete`. Intentionally reports `bytes: 0` (from S3 `CopyObject`'s
    /// sizeless XML response) rather than issuing an extra `HEAD` RPC; callers needing byte
    /// accounting use prior `list()` metadata.
    fn condemn(
        &self,
        id: &BlobId,
        expected_main_version: Option<&str>,
    ) -> Result<CondemnOutcome, BlobError> {
        let staged_meta = match self.staging.copy_blob_from(&self.main, id) {
            Ok(meta) => meta,
            Err(BlobError::NotFound(_)) => return Ok(CondemnOutcome::AlreadyAbsent),
            Err(err) => return Err(err),
        };

        match self.main.delete(id, expected_main_version) {
            Ok(true) => Ok(CondemnOutcome::Condemned {
                bytes: staged_meta.size,
            }),
            Ok(false) => Ok(CondemnOutcome::AlreadyAbsent),
            Err(BlobError::VersionMismatch { .. }) => {
                let _ = self.staging.delete(id, staged_meta.version_id.as_deref());
                Ok(CondemnOutcome::VersionRace)
            }
            Err(err) => Err(err),
        }
    }

    /// Resurrect `id` via 1-RPC server-side `CopyObject` (`main.copy_blob_from(&self.staging, id)`).
    /// Intentionally leaves `main_meta.size == 0` (omitted by S3 `CopyObject`) rather than paying
    /// an extra `HEAD` RPC; callers requiring object size should consult prior `list()` metadata
    /// or call `main_store().head(id)`.
    fn resurrect(&self, id: &BlobId) -> Result<ResurrectOutcome, BlobError> {
        let staging_ver = if self.delete_staging_on_resurrect {
            let Some(meta) = self.staging.head(id)? else {
                return Ok(ResurrectOutcome::NotInStaging);
            };
            meta.version_id
        } else {
            None
        };

        let main_meta = match self.main.copy_blob_from(&self.staging, id) {
            Ok(meta) => meta,
            Err(BlobError::NotFound(_)) => return Ok(ResurrectOutcome::NotInStaging),
            Err(err) => return Err(err),
        };

        if self.delete_staging_on_resurrect {
            self.migration_epoch.fetch_add(1, Ordering::SeqCst);
            let _ = self.staging.delete(id, staging_ver.as_deref());
        }

        Ok(ResurrectOutcome::Resurrected { main_meta })
    }

    fn resurrect_and_get(&self, id: &BlobId) -> Result<Option<Vec<u8>>, BlobError> {
        match self.resurrect(id)? {
            ResurrectOutcome::NotInStaging => Ok(None),
            ResurrectOutcome::Resurrected { .. } | ResurrectOutcome::AlreadyInMain { .. } => {
                match self.main.get(id) {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(BlobError::NotFound(_)) => match self.staging.get(id) {
                        Ok(bytes) => Ok(Some(bytes)),
                        Err(BlobError::NotFound(_)) => Ok(None),
                        Err(err) => Err(err),
                    },
                    Err(err) => Err(err),
                }
            }
        }
    }

    fn resurrect_and_get_range(
        &self,
        id: &BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>, BlobError> {
        match self.resurrect(id)? {
            ResurrectOutcome::NotInStaging => Ok(None),
            ResurrectOutcome::Resurrected { .. } | ResurrectOutcome::AlreadyInMain { .. } => {
                match self.main.get_range(id, offset, len) {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(BlobError::NotFound(_)) => match self.staging.get_range(id, offset, len) {
                        Ok(bytes) => Ok(Some(bytes)),
                        Err(BlobError::NotFound(_)) => Ok(None),
                        Err(err) => Err(err),
                    },
                    Err(err) => Err(err),
                }
            }
        }
    }

    fn migration_epoch(&self) -> u64 {
        self.migration_epoch.load(Ordering::SeqCst)
    }

    fn notify_staging_removed(&self) {
        self.migration_epoch.fetch_add(1, Ordering::SeqCst);
    }

    fn cleans_staging_on_resurrect(&self) -> bool {
        self.delete_staging_on_resurrect
    }
}

fn escape_xml_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

// -----------------------------------------------------------------------------
// StagingBlobStore (BlobStore adapter + uploader strategy helpers)
// -----------------------------------------------------------------------------

/// Counters tracking lookups through [`StagingBlobStore`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct StagingLookupStats {
    pub main_hits: u64,
    pub staging_resurrections: u64,
    pub misses: u64,
}

/// Outcome of [`StagingBlobStore::uploader_check_and_resurrect`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UploaderCheckOutcome {
    /// Found directly in `main` (1 lookup).
    MainHit(BlobMeta),
    /// Missed `main`, found in `staging`, and resurrected back to `main`.
    ResurrectedFromStaging(BlobMeta),
    /// Absent from both `main` and `staging`.
    Missing,
}

/// Outcome of uploading a blob via [`StagingBlobStore::upload_with_staging_check`] or
/// [`StagingBlobStore::upload_direct_on_main_miss`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StagingUploadOutcome {
    /// Already existed in `main`; upload skipped.
    MainHit(BlobMeta),
    /// Missed `main`, found in `staging`, and resurrected back to `main`; upload skipped.
    ResurrectedFromStaging(BlobMeta),
    /// Uploaded directly to `main`.
    UploadedToMain(BlobMeta),
}

/// [`BlobStore`] wrapper over a [`StagingTier`] for readers, pagers, and uploaders.
///
/// - **Hot `main` hit:** 1 lookup to `main` (zero overhead vs a direct [`BlobStore`]).
/// - **`staging` hit:** transparently resurrects the blob back into `main` and succeeds.
/// - **True 404 miss:** 2 lookups (`main`, then `staging`) when no concurrent resurrection
///   occurred during the call.
/// - **`delete()` and `list()`:** operate strictly on the active `main` tier (ignoring
///   `staging`); garbage collection drives `staging` enumeration and purges directly via
///   [`StagingTier`].
pub struct StagingBlobStore<T: StagingTier + ?Sized = dyn StagingTier> {
    tier: Arc<T>,
    main_hits: AtomicU64,
    staging_resurrections: AtomicU64,
    misses: AtomicU64,
}

impl<T: StagingTier + ?Sized> std::fmt::Debug for StagingBlobStore<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagingBlobStore")
            .field("stats", &self.stats())
            .finish()
    }
}

impl<T: StagingTier + ?Sized> StagingBlobStore<T> {
    /// Wrap `tier` as a [`BlobStore`].
    pub fn new(tier: Arc<T>) -> Self {
        Self {
            tier,
            main_hits: AtomicU64::new(0),
            staging_resurrections: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// Return the underlying [`StagingTier`].
    pub fn tier(&self) -> &Arc<T> {
        &self.tier
    }

    /// Return lookup counters recorded since creation or the last [`Self::reset_stats`].
    pub fn stats(&self) -> StagingLookupStats {
        StagingLookupStats {
            main_hits: self.main_hits.load(Ordering::Relaxed),
            staging_resurrections: self.staging_resurrections.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
        }
    }

    /// Reset lookup counters to zero.
    pub fn reset_stats(&self) {
        self.main_hits.store(0, Ordering::Relaxed);
        self.staging_resurrections.store(0, Ordering::Relaxed);
        self.misses.store(0, Ordering::Relaxed);
    }

    /// **Uploader Strategy A (remote existence check):** check `main` first; on miss, check
    /// `staging` and resurrect to `main` before returning.
    ///
    /// Models remote uploaders that want to avoid transmitting blob bytes over the wire if the
    /// blob is already present in either `main` or `staging`.
    pub fn uploader_check_and_resurrect(
        &self,
        id: &BlobId,
    ) -> Result<UploaderCheckOutcome, RegistryError> {
        for attempt in 0..MAX_MIGRATION_RETRIES {
            let epoch = self.tier.migration_epoch();
            if let Some(meta) = self.tier.main_store().head(id)? {
                self.main_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(UploaderCheckOutcome::MainHit(meta));
            }

            match self.tier.resurrect(id)? {
                ResurrectOutcome::Resurrected { main_meta } => {
                    self.staging_resurrections.fetch_add(1, Ordering::Relaxed);
                    return Ok(UploaderCheckOutcome::ResurrectedFromStaging(main_meta));
                }
                ResurrectOutcome::AlreadyInMain { main_meta } => {
                    self.main_hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(UploaderCheckOutcome::MainHit(main_meta));
                }
                ResurrectOutcome::NotInStaging => {}
            }

            if attempt + 1 < MAX_MIGRATION_RETRIES && self.tier.migration_epoch() != epoch {
                continue;
            }
            break;
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        Ok(UploaderCheckOutcome::Missing)
    }

    /// **Uploader Strategy A (full upload):** check `main`, then `staging` (resurrecting on
    /// hit), and only `main.put(id, data)` on a miss in both tiers.
    pub fn upload_with_staging_check(
        &self,
        id: &BlobId,
        data: &[u8],
    ) -> Result<StagingUploadOutcome, RegistryError> {
        match self.uploader_check_and_resurrect(id)? {
            UploaderCheckOutcome::MainHit(meta) => Ok(StagingUploadOutcome::MainHit(meta)),
            UploaderCheckOutcome::ResurrectedFromStaging(meta) => {
                Ok(StagingUploadOutcome::ResurrectedFromStaging(meta))
            }
            UploaderCheckOutcome::Missing => {
                let meta = self.tier.main_store().put(id, data)?;
                Ok(StagingUploadOutcome::UploadedToMain(meta))
            }
        }
    }

    /// **Uploader Strategy B (local direct upload on `main` miss):** check `main` ONLY; on
    /// miss, immediately `main.put(id, data)` without paying a second lookup to `staging`.
    ///
    /// Models local uploaders that already hold the blob bytes in memory: cold uploads avoid
    /// the extra `staging` lookup, and if an identical copy existed in `staging`, Phase 2
    /// automatically deletes the stale `staging` duplicate.
    pub fn upload_direct_on_main_miss(
        &self,
        id: &BlobId,
        data: &[u8],
    ) -> Result<StagingUploadOutcome, RegistryError> {
        if let Some(meta) = self.tier.main_store().head(id)? {
            self.main_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(StagingUploadOutcome::MainHit(meta));
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let meta = self.tier.main_store().put(id, data)?;
        Ok(StagingUploadOutcome::UploadedToMain(meta))
    }
}

impl<T: StagingTier + ?Sized> BlobStore for StagingBlobStore<T> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.tier.main_store().put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        for attempt in 0..MAX_MIGRATION_RETRIES {
            let epoch = self.tier.migration_epoch();
            match self.tier.main_store().get(id) {
                Ok(bytes) => {
                    self.main_hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(bytes);
                }
                Err(BlobError::NotFound(_)) => {}
                Err(err) => return Err(err),
            }

            if let Some(bytes) = self.tier.resurrect_and_get(id)? {
                self.staging_resurrections.fetch_add(1, Ordering::Relaxed);
                return Ok(bytes);
            }

            if attempt + 1 < MAX_MIGRATION_RETRIES && self.tier.migration_epoch() != epoch {
                continue;
            }
            break;
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        Err(BlobError::NotFound(*id))
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        for attempt in 0..MAX_MIGRATION_RETRIES {
            let epoch = self.tier.migration_epoch();
            match self.tier.main_store().get_range(id, offset, len) {
                Ok(bytes) => {
                    self.main_hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(bytes);
                }
                Err(BlobError::NotFound(_)) => {}
                Err(err) => return Err(err),
            }

            if let Some(bytes) = self.tier.resurrect_and_get_range(id, offset, len)? {
                self.staging_resurrections.fetch_add(1, Ordering::Relaxed);
                return Ok(bytes);
            }

            if attempt + 1 < MAX_MIGRATION_RETRIES && self.tier.migration_epoch() != epoch {
                continue;
            }
            break;
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        Err(BlobError::NotFound(*id))
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        for attempt in 0..MAX_MIGRATION_RETRIES {
            let epoch = self.tier.migration_epoch();
            if let Some(meta) = self.tier.main_store().head(id)? {
                self.main_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(Some(meta));
            }

            match self.tier.resurrect(id)? {
                ResurrectOutcome::Resurrected { main_meta } => {
                    self.staging_resurrections.fetch_add(1, Ordering::Relaxed);
                    return Ok(Some(main_meta));
                }
                ResurrectOutcome::AlreadyInMain { main_meta } => {
                    self.main_hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(Some(main_meta));
                }
                ResurrectOutcome::NotInStaging => {}
            }

            if attempt + 1 < MAX_MIGRATION_RETRIES && self.tier.migration_epoch() != epoch {
                continue;
            }
            break;
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        Ok(None)
    }

    /// Operates strictly on `main` (ignoring `staging`).
    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.tier.main_store().delete(id, expected_version)
    }

    /// Lists blobs strictly in `main` (ignoring `staging`).
    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.tier.main_store().list(class)
    }
}

// -----------------------------------------------------------------------------
// StagingGarbageCollector
// -----------------------------------------------------------------------------

/// Timing and safety configuration for [`StagingGarbageCollector`].
///
/// Enforces the Phase 2 final-delete safety invariant:
/// `staging_grace_ms > freshness_window_f_ms + max_commit_time_ms + clock_slack_ms`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StagingGcConfig {
    /// Maximum age `F` (ms) an uploader's existence cache may trust a prior lookup (`0` when
    /// uploaders always check the store directly).
    pub freshness_window_f_ms: u64,
    /// Longest time (ms) between an uploader's existence check / put and durable publication
    /// of the referencing root.
    pub max_commit_time_ms: u64,
    /// Clock skew margin (ms) between uploaders, store timestamps, and collector.
    pub clock_slack_ms: u64,
    /// Optional freshness filter (ms) in `main` before condemning unmarked blobs to `staging`.
    /// Setting `0` condemns every unmarked blob immediately; a short window (e.g.
    /// `max_commit_time_ms`) avoids churning in-flight uploads through `staging`.
    pub condemn_grace_ms: u64,
    /// Minimum dwell time (ms) an unmarked blob must sit untouched in `staging` before Phase 2
    /// permanently deletes it.
    pub staging_grace_ms: u64,
    /// When `true`, abort the sweep (condemning and deleting zero blobs) if mark encounters
    /// any missing or unreadable `BlobClass::Index` blob.
    pub abort_on_missing_index: bool,
    /// When `true`, verify each fetched `BlobClass::Index` blob's digest against its `BlobId`.
    pub verify_index_blobs: bool,
}

impl Default for StagingGcConfig {
    fn default() -> Self {
        Self {
            freshness_window_f_ms: 0,
            max_commit_time_ms: 5 * 60 * 1000, // 5 minutes
            clock_slack_ms: 60 * 1000,         // 1 minute
            condemn_grace_ms: 5 * 60 * 1000,   // avoid condemning active uploads
            staging_grace_ms: 15 * 60 * 1000,  // 15 minutes (> 6 minutes)
            abort_on_missing_index: true,
            verify_index_blobs: false,
        }
    }
}

impl StagingGcConfig {
    /// Construct and validate a [`StagingGcConfig`] with `abort_on_missing_index = true`.
    pub fn new(
        freshness_window_f_ms: u64,
        max_commit_time_ms: u64,
        clock_slack_ms: u64,
        condemn_grace_ms: u64,
        staging_grace_ms: u64,
    ) -> Result<Self, RegistryError> {
        let cfg = Self {
            freshness_window_f_ms,
            max_commit_time_ms,
            clock_slack_ms,
            condemn_grace_ms,
            staging_grace_ms,
            abort_on_missing_index: true,
            verify_index_blobs: false,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate that `staging_grace_ms > freshness_window_f_ms + max_commit_time_ms + clock_slack_ms`.
    pub fn validate(&self) -> Result<(), RegistryError> {
        let min_exclusive = self
            .freshness_window_f_ms
            .checked_add(self.max_commit_time_ms)
            .and_then(|sum| sum.checked_add(self.clock_slack_ms))
            .ok_or_else(|| {
                RegistryError::InvalidGcConfig(
                    "freshness_window_f_ms + max_commit_time_ms + clock_slack_ms overflows u64"
                        .into(),
                )
            })?;

        if self.staging_grace_ms <= min_exclusive {
            return Err(RegistryError::InvalidGcConfig(format!(
                "staging_grace_ms ({}) must strictly exceed freshness_window_f_ms ({}) + max_commit_time_ms ({}) + clock_slack_ms ({}) = {min_exclusive}",
                self.staging_grace_ms,
                self.freshness_window_f_ms,
                self.max_commit_time_ms,
                self.clock_slack_ms,
            )));
        }

        Ok(())
    }
}

/// Output of [`StagingGarbageCollector::mark`].
///
/// Notice that unlike [`crate::MarkResult`], no registry `MarkLease`, reservation pin table,
/// or per-blob stripe lock state is required.
#[derive(Clone, Debug)]
pub struct StagingMarkResult {
    /// Timestamp captured strictly BEFORE enumerating roots or listing either tier.
    pub mark_start_ms: u64,
    /// Number of unique committed root `BlobId`s gathered across registry, live jobs, and
    /// live volumes.
    pub root_count: usize,
    /// All `BlobId`s reachable from committed roots via `IndexEnvelope` reference lists.
    pub marked: HashSet<BlobId>,
    /// Missing or unreadable `BlobClass::Index` blobs observed during mark traversal.
    pub dangling_refs: Vec<DanglingRef>,
    /// Parent pointer for each marked blob (for detecting missing data blobs during sweep).
    parent_of: HashMap<BlobId, Option<BlobId>>,
    /// Set of `BlobId`s already recorded in `dangling_refs` during mark.
    dangling_ids: HashSet<BlobId>,
}

/// Intermediate output of Phase 1 (`sweep_phase1_condemn`), passed to Phase 2
/// (`sweep_phase2_purge`).
#[derive(Clone, Debug)]
pub struct CondemnPhaseResult {
    pub scanned_main_count: usize,
    pub condemned_count: usize,
    pub condemned_bytes: u64,
    pub skipped_fresh_count: usize,
    pub skipped_version_race_count: usize,
    main_present: HashSet<BlobId>,
    main_surviving: HashSet<BlobId>,
    just_condemned: HashSet<BlobId>,
}

/// Summary report returned after a completed [`StagingGarbageCollector`] cycle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StagingGcReport {
    pub mark_start_ms: u64,
    pub root_count: usize,
    pub marked_count: usize,
    pub scanned_main_count: usize,
    pub scanned_staging_count: usize,
    pub condemned_count: usize,
    pub condemned_bytes: u64,
    pub skipped_fresh_count: usize,
    pub skipped_version_race_count: usize,
    pub resurrected_marked_count: usize,
    pub cleaned_duplicate_count: usize,
    pub skipped_staging_grace_count: usize,
    pub skipped_staging_version_race_count: usize,
    pub purged_count: usize,
    pub purged_bytes: u64,
    pub dangling_refs: Vec<DanglingRef>,
}

impl From<StagingGcReport> for CollectionSummary {
    fn from(r: StagingGcReport) -> Self {
        Self {
            mark_start_ms: r.mark_start_ms,
            root_count: r.root_count,
            marked_count: r.marked_count,
            scanned_main_count: r.scanned_main_count,
            scanned_staging_count: r.scanned_staging_count,
            condemned_count: r.condemned_count,
            condemned_bytes: r.condemned_bytes,
            reclaimed_count: r.purged_count,
            reclaimed_bytes: r.purged_bytes,
            resurrected_count: r.resurrected_marked_count,
            dangling_refs: r.dangling_refs,
        }
    }
}

/// Reservation-free two-tier garbage collector that condemns unmarked blobs from `main` to
/// `staging` in Phase 1 and permanently deletes untouched expired blobs from `staging` in
/// Phase 2.
///
/// # Single-Active-Collector Invariant
/// At most one GC sweep may execute at a time against a given `(main, staging)` pair
/// (enforced operationally by leader election across processes, and serialized in-process on
/// a single [`StagingGarbageCollector`] instance via an internal [`Mutex`] in [`Self::collect`])
/// so Phase 1 condemnations never overlap with Phase 2 deletions.
pub struct StagingGarbageCollector {
    config: StagingGcConfig,
    registry: Arc<ManifestRegistry>,
    tier: Arc<dyn StagingTier>,
    store: StagingBlobStore<dyn StagingTier>,
    live_roots: Arc<dyn LiveRootSource>,
    volume_roots: Arc<dyn VolumeRootSource>,
    families: Option<Arc<FamilyRegistry>>,
    clock: Arc<dyn Clock>,
    collect_lock: Mutex<()>,
}

impl std::fmt::Debug for StagingGarbageCollector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagingGarbageCollector")
            .field("config", &self.config)
            .field("has_family_registry", &self.families.is_some())
            .finish()
    }
}

impl StagingGarbageCollector {
    /// Construct a new [`StagingGarbageCollector`] after validating [`StagingGcConfig`].
    pub fn new(
        config: StagingGcConfig,
        registry: Arc<ManifestRegistry>,
        tier: Arc<dyn StagingTier>,
        live_roots: Arc<dyn LiveRootSource>,
        volume_roots: Arc<dyn VolumeRootSource>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, RegistryError> {
        config.validate()?;
        let store = StagingBlobStore::new(Arc::clone(&tier));
        Ok(Self {
            config,
            registry,
            tier,
            store,
            live_roots,
            volume_roots,
            families: None,
            clock,
            collect_lock: Mutex::new(()),
        })
    }

    /// Attach a [`FamilyRegistry`] so staging mark protects every active family's `base_image`,
    /// active profile / hot-set hint blobs, and live non-family snapshots.
    pub fn with_family_registry(mut self, families: Arc<FamilyRegistry>) -> Self {
        self.families = Some(families);
        self
    }

    /// Return the active [`StagingGcConfig`].
    pub fn config(&self) -> &StagingGcConfig {
        &self.config
    }

    /// Return the underlying [`StagingTier`].
    pub fn tier(&self) -> &Arc<dyn StagingTier> {
        &self.tier
    }

    /// Run the fail-closed envelope-only mark phase over committed roots ONLY.
    ///
    /// Reads `BlobClass::Index` blobs via [`StagingBlobStore`] so any reachable index blob
    /// previously condemned to `staging` is transparently read and resurrected back to `main`.
    pub fn mark(&self) -> Result<StagingMarkResult, RegistryError> {
        // Record mark_start_ms strictly BEFORE enumerating roots or listing either tier.
        let mark_start_ms = self.clock.now_unix_ms();

        // Gather ONLY committed roots — no pre-upload reservations or MarkLease needed!
        let mut root_ids = self.registry.collect_committed_roots(mark_start_ms);
        if let Some(families) = &self.families {
            root_ids.extend(families.global_roots());
        }
        let live_job_roots = self.live_roots.live_job_roots()?;
        let volume_roots = self.volume_roots.live_volume_roots()?;

        root_ids.extend(live_job_roots);
        root_ids.extend(volume_roots.iter_all());

        let mut marked: HashSet<BlobId> = HashSet::new();
        let mut parent_of: HashMap<BlobId, Option<BlobId>> = HashMap::new();
        let mut queue: VecDeque<(Option<BlobId>, BlobId)> = VecDeque::new();
        let mut root_count = 0usize;

        for id in root_ids {
            if marked.insert(id) {
                root_count += 1;
                parent_of.insert(id, None);
                queue.push_back((None, id));
            }
        }

        let mut dangling_refs = Vec::new();
        let mut dangling_ids = HashSet::new();

        while let Some((parent, id)) = queue.pop_front() {
            if id.tag.class() != BlobClass::Index {
                continue;
            }

            let bytes = if self.config.verify_index_blobs {
                self.store.get_verified(&id)
            } else {
                self.store.get(&id)
            };

            match bytes {
                Ok(raw) => match IndexEnvelope::parse_refs(&raw) {
                    Ok((_kind, refs)) => {
                        for child in refs {
                            if marked.insert(child) {
                                parent_of.insert(child, Some(id));
                                queue.push_back((Some(id), child));
                            }
                        }
                    }
                    Err(err) => {
                        dangling_ids.insert(id);
                        dangling_refs.push(DanglingRef {
                            parent,
                            missing: id,
                            reason: DanglingReason::InvalidIndexEnvelope(err.to_string()),
                        });
                    }
                },
                Err(BlobError::NotFound(_)) => {
                    dangling_ids.insert(id);
                    dangling_refs.push(DanglingRef {
                        parent,
                        missing: id,
                        reason: DanglingReason::MissingIndexBlob,
                    });
                }
                Err(err @ BlobError::BlobIdMismatch { .. }) if self.config.verify_index_blobs => {
                    dangling_ids.insert(id);
                    dangling_refs.push(DanglingRef {
                        parent,
                        missing: id,
                        reason: DanglingReason::InvalidIndexEnvelope(err.to_string()),
                    });
                }
                Err(other) => {
                    return Err(RegistryError::Blob(other));
                }
            }
        }

        sort_dangling_refs(&mut dangling_refs);

        if self.config.abort_on_missing_index && !dangling_refs.is_empty() {
            return Err(RegistryError::MarkAborted { dangling_refs });
        }

        Ok(StagingMarkResult {
            mark_start_ms,
            root_count,
            marked,
            dangling_refs,
            parent_of,
            dangling_ids,
        })
    }

    /// Run Phase 1 only: condemn unmarked blobs in `main` (past `condemn_grace_ms`) to
    /// `staging`. Nothing is permanently deleted.
    pub fn sweep_phase1_condemn(
        &self,
        mark: &StagingMarkResult,
    ) -> Result<CondemnPhaseResult, RegistryError> {
        if self.config.abort_on_missing_index && !mark.dangling_refs.is_empty() {
            return Err(RegistryError::MarkAborted {
                dangling_refs: mark.dangling_refs.clone(),
            });
        }

        let main_objects = self.tier.main_store().list(None)?;
        let scanned_main_count = main_objects.len();

        let mut main_present = HashSet::with_capacity(scanned_main_count);
        let mut main_surviving = HashSet::with_capacity(scanned_main_count);
        let mut just_condemned = HashSet::new();
        let mut condemned_count = 0usize;
        let mut condemned_bytes = 0u64;
        let mut skipped_fresh_count = 0usize;
        let mut skipped_version_race_count = 0usize;

        for (id, meta) in main_objects {
            main_present.insert(id);

            if mark.marked.contains(&id) {
                main_surviving.insert(id);
                continue;
            }

            if self.config.condemn_grace_ms > 0 {
                let condemn_deadline = meta
                    .last_written_unix_ms
                    .saturating_add(self.config.condemn_grace_ms);
                if condemn_deadline >= mark.mark_start_ms {
                    skipped_fresh_count += 1;
                    main_surviving.insert(id);
                    continue;
                }
            }

            match self.tier.condemn(&id, meta.version_id.as_deref())? {
                CondemnOutcome::Condemned { bytes } => {
                    condemned_count += 1;
                    let effective_bytes = if bytes > 0 { bytes } else { meta.size };
                    condemned_bytes = condemned_bytes.saturating_add(effective_bytes);
                    just_condemned.insert(id);
                }
                CondemnOutcome::VersionRace => {
                    skipped_version_race_count += 1;
                    main_surviving.insert(id);
                }
                CondemnOutcome::AlreadyAbsent => {}
            }
        }

        Ok(CondemnPhaseResult {
            scanned_main_count,
            condemned_count,
            condemned_bytes,
            skipped_fresh_count,
            skipped_version_race_count,
            main_present,
            main_surviving,
            just_condemned,
        })
    }

    /// Run Phase 2 only: scan `staging`, resurrect any marked blob back to `main`, clean up
    /// stale duplicates already present in `main`, retain entries still within
    /// `staging_grace_ms`, and permanently delete untouched expired entries.
    pub fn sweep_phase2_purge(
        &self,
        mark: &StagingMarkResult,
        phase1: &CondemnPhaseResult,
    ) -> Result<StagingGcReport, RegistryError> {
        if self.config.abort_on_missing_index && !mark.dangling_refs.is_empty() {
            return Err(RegistryError::MarkAborted {
                dangling_refs: mark.dangling_refs.clone(),
            });
        }

        let staging_objects = self.tier.staging_store().list(None)?;
        let scanned_staging_count = staging_objects.len();

        let mut staging_present = HashSet::with_capacity(scanned_staging_count);
        let mut resurrected_marked_count = 0usize;
        let mut cleaned_duplicate_count = 0usize;
        let mut skipped_staging_grace_count = 0usize;
        let mut skipped_staging_version_race_count = 0usize;
        let mut purged_count = 0usize;
        let mut purged_bytes = 0u64;

        for (id, staging_meta) in staging_objects {
            staging_present.insert(id);

            // 1. NEVER delete a marked blob: resurrect it back to `main` (or remove only the
            //    stale `staging` duplicate if `main` already holds it).
            if mark.marked.contains(&id) {
                if phase1.main_surviving.contains(&id) {
                    self.tier.notify_staging_removed();
                    match self
                        .tier
                        .staging_store()
                        .delete(&id, staging_meta.version_id.as_deref())
                    {
                        Ok(true) => cleaned_duplicate_count += 1,
                        Ok(false) => {}
                        Err(BlobError::VersionMismatch { .. }) => {
                            skipped_staging_version_race_count += 1;
                        }
                        Err(err) => return Err(RegistryError::Blob(err)),
                    }
                } else {
                    match self.tier.resurrect(&id)? {
                        ResurrectOutcome::Resurrected { .. } => {
                            resurrected_marked_count += 1;
                            // In lazy-del mode (`!cleans_staging_on_resurrect()`), defer
                            // removing the stale `staging` duplicate to the next GC cycle
                            // (where Phase 1's `main.list` confirms `id` in `main_surviving`
                            // before deleting from `staging`).
                        }
                        ResurrectOutcome::AlreadyInMain { .. } => {
                            // Already present in `main` (e.g. concurrent resurrection);
                            // nothing was deleted from `staging` here.
                        }
                        ResurrectOutcome::NotInStaging => {}
                    }
                }
                continue;
            }

            // 2. Skip blobs condemned during Phase 1 of this exact sweep.
            if phase1.just_condemned.contains(&id) {
                skipped_staging_grace_count += 1;
                continue;
            }

            // 3. If Phase 1 already saw `id` surviving in `main`, remove only the stale
            //    duplicate in `staging` (not counted as a permanent deletion).
            if phase1.main_surviving.contains(&id) {
                self.tier.notify_staging_removed();
                match self
                    .tier
                    .staging_store()
                    .delete(&id, staging_meta.version_id.as_deref())
                {
                    Ok(true) => cleaned_duplicate_count += 1,
                    Ok(false) => {}
                    Err(BlobError::VersionMismatch { .. }) => {
                        skipped_staging_version_race_count += 1;
                    }
                    Err(err) => return Err(RegistryError::Blob(err)),
                }
                continue;
            }

            // 4. Enforce staging_grace_ms against mark_start_ms.
            let staging_deadline = staging_meta
                .last_written_unix_ms
                .saturating_add(self.config.staging_grace_ms);
            if staging_deadline >= mark.mark_start_ms {
                skipped_staging_grace_count += 1;
                continue;
            }

            // 5. Final pre-delete check against `main`: if concurrently resurrected or
            //    re-uploaded to `main`, remove only the stale `staging` duplicate.
            if self.tier.main_store().head(&id)?.is_some() {
                self.tier.notify_staging_removed();
                match self
                    .tier
                    .staging_store()
                    .delete(&id, staging_meta.version_id.as_deref())
                {
                    Ok(true) => cleaned_duplicate_count += 1,
                    Ok(false) => {}
                    Err(BlobError::VersionMismatch { .. }) => {
                        skipped_staging_version_race_count += 1;
                    }
                    Err(err) => return Err(RegistryError::Blob(err)),
                }
                continue;
            }

            // 6. Permanently delete untouched expired blob from `staging`.
            match self
                .tier
                .staging_store()
                .delete(&id, staging_meta.version_id.as_deref())
            {
                Ok(true) => {
                    purged_count += 1;
                    purged_bytes = purged_bytes.saturating_add(staging_meta.size);
                }
                Ok(false) => {
                    // Already removed (e.g. concurrent LocalStagingTier atomic resurrect).
                }
                Err(BlobError::VersionMismatch { .. }) => {
                    skipped_staging_version_race_count += 1;
                }
                Err(err) => return Err(RegistryError::Blob(err)),
            }
        }

        // Any marked blob missing from BOTH `main` and `staging` is genuinely dangling.
        // Re-check `main.head` on apparent misses so a concurrent reader resurrecting a marked
        // blob out of `staging` between Phase 1's `main.list` and Phase 2's `staging.list`
        // never produces a false dangling reference.
        let mut dangling_refs = mark.dangling_refs.clone();
        for (&id, &parent) in &mark.parent_of {
            if !phase1.main_present.contains(&id)
                && !staging_present.contains(&id)
                && !mark.dangling_ids.contains(&id)
                && self.tier.main_store().head(&id)?.is_none()
            {
                let reason = if id.tag.class() == BlobClass::Index {
                    DanglingReason::MissingIndexBlob
                } else {
                    DanglingReason::MissingDataBlob
                };
                dangling_refs.push(DanglingRef {
                    parent,
                    missing: id,
                    reason,
                });
            }
        }
        sort_dangling_refs(&mut dangling_refs);

        Ok(StagingGcReport {
            mark_start_ms: mark.mark_start_ms,
            root_count: mark.root_count,
            marked_count: mark.marked.len(),
            scanned_main_count: phase1.scanned_main_count,
            scanned_staging_count,
            condemned_count: phase1.condemned_count,
            condemned_bytes: phase1.condemned_bytes,
            skipped_fresh_count: phase1.skipped_fresh_count,
            skipped_version_race_count: phase1.skipped_version_race_count,
            resurrected_marked_count,
            cleaned_duplicate_count,
            skipped_staging_grace_count,
            skipped_staging_version_race_count,
            purged_count,
            purged_bytes,
            dangling_refs,
        })
    }

    /// Run Phase 1 (`condemn`) followed by Phase 2 (`purge`) against a completed
    /// [`StagingMarkResult`].
    pub fn sweep(&self, mark: &StagingMarkResult) -> Result<StagingGcReport, RegistryError> {
        let phase1 = self.sweep_phase1_condemn(mark)?;
        self.sweep_phase2_purge(mark, &phase1)
    }

    /// Run a complete fail-closed mark + condemn + purge cycle.
    ///
    /// Serialized per instance via an internal mutex so concurrent callers on the same
    /// collector cannot overlap Phase 1 condemnations with Phase 2 purges.
    pub fn collect(&self) -> Result<StagingGcReport, RegistryError> {
        let _guard = self.collect_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mark = self.mark()?;
        self.sweep(&mark)
    }
}

impl BlobCollector for StagingGarbageCollector {
    fn collect_summary(&self) -> Result<CollectionSummary, RegistryError> {
        self.collect().map(CollectionSummary::from)
    }
}

fn leaf_manifest_sidecar_path(root: &Path, id: &BlobId) -> Result<PathBuf, BlobError> {
    let _alg = id.tag.algorithm()?;
    let name = format!(
        "{}-{}.lm",
        id.tag.class().key_prefix(),
        hex_encode(&id.digest)
    );
    Ok(root.join("lm").join(name))
}

fn move_leaf_manifest_sidecar(
    src_root: &Path,
    dst_root: &Path,
    id: &BlobId,
) -> Result<(), BlobError> {
    let src = leaf_manifest_sidecar_path(src_root, id)?;
    if !src.try_exists().unwrap_or(false) {
        return Ok(());
    }
    let dst = leaf_manifest_sidecar_path(dst_root, id)?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::rename(&src, &dst) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == ErrorKind::CrossesDevices => {
            copy_leaf_manifest_sidecar(src_root, dst_root, id)?;
            match fs::remove_file(&src) {
                Ok(()) => Ok(()),
                Err(rm) if rm.kind() == ErrorKind::NotFound => Ok(()),
                Err(rm) => Err(BlobError::Io(rm)),
            }
        }
        Err(e) => Err(BlobError::Io(e)),
    }
}

fn copy_leaf_manifest_sidecar(
    src_root: &Path,
    dst_root: &Path,
    id: &BlobId,
) -> Result<(), BlobError> {
    let src = leaf_manifest_sidecar_path(src_root, id)?;
    let bytes = match fs::read(&src) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(BlobError::Io(e)),
    };
    let dst = leaf_manifest_sidecar_path(dst_root, id)?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    static LM_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = LM_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dst.with_file_name(format!(".tmp-lm-{}-{seq}", std::process::id()));
    fs::write(&tmp, &bytes)?;
    if let Err(e) = fs::rename(&tmp, &dst) {
        let _ = fs::remove_file(&tmp);
        return Err(BlobError::Io(e));
    }
    Ok(())
}

fn touch_file_mtime(path: &Path, unix_ms: u64) -> io::Result<fs::Metadata> {
    let file = OpenOptions::new().write(true).open(path)?;
    let ts = UNIX_EPOCH + Duration::from_millis(unix_ms);
    file.set_modified(ts)?;
    file.metadata()
}

fn sort_dangling_refs(refs: &mut [DanglingRef]) {
    refs.sort_by_key(|r| (r.missing, r.parent));
}
