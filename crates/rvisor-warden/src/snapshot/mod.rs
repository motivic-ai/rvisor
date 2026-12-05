//! Live sandbox snapshot capture and lazy restore wiring for `rvisor-warden`.
//!
//! Bridges [`rvisor_warden_snapshot::SnapshotEngine`] (S1/S3/S4/S5a/S5b + Issue #100
//! persistent CoW extent trees + `BlobProfile`) into [`crate::runtime::RunningSandbox`],
//! supporting any [`rvisor_blob::BlobStore`] — including `LocalDirStore`,
//! `rvisor_blob::FamilyArenaStore`, and `rvisor_worker_pager::PagerClientBlobStore`
//! over shared-memory `rvisor-ring` IPC.

mod cancel_store;
mod capture;

#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock, Weak};

use rvisor_blob::{BlobId, BlobStore};
use rvisor_kernel_core::Platform;
use rvisor_kernel_mm::MmManager;
use rvisor_kernel_sys::{Kernel, VcpuRegistry};
use rvisor_kernel_table::QuiescenceDomain;
use rvisor_kernel_task::{ClockOffsets, StopTheWorldCoordinator, TaskTables};
use rvisor_protocol::JobId;
use rvisor_warden_data::{DataSessionSnapshot, LeaseGuardian, RestoredDataSession};
use rvisor_warden_snapshot::{
    BackingStatsSnapshot, BlobProfile, BlobProfileRecorder, CaptureOptions, CommittedSnapshot,
    GuestCpuFeatures, PreloadReport, SnapshotExtentBacking, SnapshotLineage, SnapshotManifest,
};
use rvisor_worker_pager::{PagerClient, PagerClientBlobStore};

use crate::error::WardenError;
use crate::fs_mount::{FsSnapshotGuard, WardenDataFile};
use crate::vdso::GuestVdso;

/// Outcome of applying M3 clone hygiene to a sandbox's `/run/rvisor/data` state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataCloneHygieneOutcome {
    /// Number of live parent `/run/rvisor/data` connections detached (`0` if none open).
    pub detached_parent_connections: usize,
    /// Clone-restored data session (`RestoreMode::Clone`, zero leases, zero in-flight queue
    /// claims, read-only Ring cursors preserved).
    pub restored_session: RestoredDataSession,
}

/// Apply M3 clone-restore hygiene to `/run/rvisor/data`:
/// 1. Detaches every open parent `/run/rvisor/data` connection and wipes scoped object/session
///    grants so the sibling clone can never inherit parent sockets or sessions.
/// 2. Restores `snapshot` with [`DataSessionSnapshot::restore_clone`], stripping 100% of held
///    leases from `clone_guardian` and 100% of in-flight queue claims while preserving read-only
///    Ring reader cursor positions.
pub fn restore_data_session_for_clone(
    parent_data: Option<&WardenDataFile>,
    snapshot: &DataSessionSnapshot,
    new_job_id: JobId,
    clone_guardian: &LeaseGuardian,
) -> DataCloneHygieneOutcome {
    let detached_parent_connections = parent_data.map_or(0, WardenDataFile::detach_for_clone);
    let restored_session = snapshot.restore_clone(new_job_id, clone_guardian);
    DataCloneHygieneOutcome {
        detached_parent_connections,
        restored_session,
    }
}

/// Connect to a host `PagerDaemon` over its Unix socket (`rvisor-ring` shared-memory
/// IPC) and wrap the session as a thread-safe [`PagerClientBlobStore`] usable directly
/// with [`crate::runtime::RunningSandbox::restore_native`] and `snapshot_live`.
pub fn connect_pager_blob_store(
    job_id: JobId,
    socket_path: impl AsRef<Path>,
) -> Result<Arc<PagerClientBlobStore>, WardenError> {
    let client = PagerClient::connect_unix(job_id, socket_path)
        .map_err(|err| WardenError::Internal(format!("pager connect failed: {err}")))?;
    Ok(Arc::new(PagerClientBlobStore::new(client)))
}

/// Metadata returned alongside a restored [`crate::runtime::RunningSandbox`].
#[derive(Clone, Debug)]
pub struct LiveRestoreInfo {
    /// Content-addressed manifest `BlobId` that was restored.
    pub manifest_id: BlobId,
    /// Decoded snapshot manifest.
    pub manifest: SnapshotManifest,
    /// Effective `JobId` (`manifest.job_id` on `Resume`, `new_job_id` on `Clone`).
    pub effective_job_id: JobId,
    /// Active sandbox epoch (`manifest.sandbox_epoch` on `Resume`, strictly bumped on `Clone`).
    pub sandbox_epoch: u64,
    /// Monotonic/realtime/boottime clock offsets installed into the restored sandbox's `ClockRebase`.
    pub clock_offsets: ClockOffsets,
    /// Fresh 32-byte CSPRNG seed generated via `host().fill_random` (present iff `RestoreMode::Clone`).
    pub reseeded_rng_seed: Option<[u8; 32]>,
    /// Warm preload metrics when a [`BlobProfile`] was supplied to [`rvisor_warden_snapshot::RestoreOptions`].
    pub preload_report: PreloadReport,
}

/// Outcome of a live (`SnapshotMode::Fork`) snapshot paired with an
/// `after_phase1` hook that runs immediately after Phase 1 CoW freeze and guest
/// resume, overlapping with Phase 2 blob hashing and writes.
#[derive(Debug)]
pub(crate) enum LiveSnapshotWithHookOutcome {
    /// Phase 1 failed before the world was unfrozen for Phase 2; `after_phase1`
    /// was not invoked.
    Phase1Failed(WardenError),
    /// Phase 1 succeeded, `after_phase1` returned `Ok(())`, and Phase 2
    /// committed durably to the `BlobStore`.
    Committed(Box<CommittedSnapshot>),
    /// Phase 1 succeeded and `after_phase1` returned `Ok(())`, but Phase 2
    /// failed while hashing/writing blobs. Callers must not re-run
    /// `after_phase1` or fence a healthy resumed sandbox.
    Phase2FailedAfterHook(WardenError),
    /// Phase 1 succeeded, `after_phase1` returned `Err(msg)`. Phase 2 was
    /// cancelled/discarded and snapshot lineage was not advanced.
    HookFailed(String),
}

/// Object-safe live snapshot & lazy-backing introspection seam stored inside [`crate::runtime::RunningSandbox`].
pub(crate) trait LiveSnapshotOps: Send + Sync {
    fn snapshot_live(
        &self,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
    ) -> Result<CommittedSnapshot, WardenError>;

    /// Live snapshot (`SnapshotMode::Fork`) running `after_phase1` right after
    /// Phase 1 CoW freeze, guest resume, and `teardown_gate` release, in
    /// parallel with Phase 2 blob hashing and writes while `lineage` and
    /// `commit_gate` remain held. If `after_phase1` returns `Err`, Phase 2
    /// cancellation is signalled first, then `on_hook_failure` runs immediately
    /// (before waiting for Phase 2 to unwind).
    fn snapshot_live_with_after_phase1(
        &self,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
        after_phase1: &mut dyn FnMut() -> Result<(), String>,
        on_hook_failure: &mut dyn FnMut(),
    ) -> LiveSnapshotWithHookOutcome;

    /// A snapshot that ends the sandbox: the world stays stopped through the commit and
    /// `end`; if `end` returns `true` the guest is killed before the world resumes.
    fn snapshot_and_end(
        &self,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
        end: &mut dyn FnMut(&CommittedSnapshot) -> bool,
    ) -> Result<CommittedSnapshot, WardenError>;

    /// Compute a host-side `O(dirty_inodes)` overlay diff under a brief STW pause.
    fn fs_diff(
        &self,
        opts: &rvisor_warden_guestfs::FsDiffOptions,
    ) -> Result<rvisor_warden_guestfs::FsDiff, WardenError>;

    /// Export a portable `RVIM` rootfs image under a brief STW pause without capturing
    /// RAM, `RVFS`, `RVPT`, or GPU state. When `stop_after` is `true`, keeps the world
    /// stopped through `on_committed` and kills the guest if it returns `true`.
    fn export_image_live(
        &self,
        store: &Arc<dyn BlobStore>,
        stop_after: bool,
        on_committed: Option<&mut dyn FnMut(&crate::rootfs::ExportedImage) -> bool>,
    ) -> Result<crate::rootfs::ExportedImage, WardenError>;

    fn backing_stats(&self) -> BackingStatsSnapshot;

    fn finish_blob_profile(&self) -> Option<BlobProfile>;

    fn sandbox_epoch(&self) -> u64;

    fn lineage(&self) -> SnapshotLineage;

    fn guest_cpu(&self) -> Option<GuestCpuFeatures>;

    fn fatal_error(&self) -> Option<String>;

    fn has_mounted_volumes(&self) -> bool;
}

/// Concrete platform-typed live snapshot state attached to a [`crate::runtime::RunningSandbox`].
///
/// Holds a [`Weak`] reference to `MmManager<P>` gated by `teardown_gate` so the
/// runner thread retains sole strong ownership of `MmManager<P>` during teardown.
/// `commit_gate` is read-held from Phase 1 until the frozen extent holds drop, and
/// the runner write-locks it before sampling `ExtentPool::live_frames()`.
pub(crate) struct LiveSnapshotState<P: Platform + 'static> {
    pub(crate) tasks: Arc<TaskTables>,
    pub(crate) quiescence: Arc<QuiescenceDomain>,
    pub(crate) mm: Weak<MmManager<P>>,
    pub(crate) kernel: Weak<Kernel>,
    pub(crate) as_raw_id: u64,
    pub(crate) vcpus: Arc<VcpuRegistry>,
    pub(crate) stw: StopTheWorldCoordinator,
    pub(crate) exited: Arc<AtomicBool>,
    pub(crate) teardown_gate: Arc<RwLock<bool>>,
    pub(crate) commit_gate: Arc<RwLock<()>>,
    pub(crate) lineage: Mutex<SnapshotLineage>,
    pub(crate) vdso: Option<Arc<GuestVdso>>,
    pub(crate) profile_recorder: Option<Arc<BlobProfileRecorder>>,
    pub(crate) backings: Vec<Arc<SnapshotExtentBacking>>,
    pub(crate) fs_guard: FsSnapshotGuard,
    pub(crate) signal_delivery_lock: Arc<Mutex<()>>,
    pub(crate) exec_env: Vec<u8>,
    pub(crate) guest_cpu: Option<GuestCpuFeatures>,
    #[cfg(test)]
    pub(crate) test_on_task_capture: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(crate) test_after_vfs_capture: Option<Arc<dyn Fn() + Send + Sync>>,
}
