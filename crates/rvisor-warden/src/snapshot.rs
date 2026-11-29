//! Live sandbox snapshot capture and lazy restore wiring for `rvisor-warden`.
//!
//! Bridges [`rvisor_warden_snapshot::SnapshotEngine`] (S1/S3/S4/S5a/S5b + Issue #100
//! persistent CoW extent trees + `BlobProfile`) into [`crate::runtime::RunningSandbox`],
//! supporting any [`rvisor_blob::BlobStore`] — including `LocalDirStore`,
//! `rvisor_blob::FamilyArenaStore`, and `rvisor_worker_pager::PagerClientBlobStore`
//! over shared-memory `rvisor-ring` IPC.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use rvisor_blob::{BlobId, BlobStore};
use rvisor_kernel_core::Platform;
use rvisor_kernel_core::kind::{AddressSpace, Task};
use rvisor_kernel_mm::MmManager;
use rvisor_kernel_sys::VcpuRegistry;
use rvisor_kernel_table::{Handle, QuiescenceDomain};
use rvisor_kernel_task::{ClockOffsets, ClockRebase, StopTheWorldCoordinator, TaskTables};
use rvisor_protocol::JobId;
use rvisor_warden_snapshot::{
    BackingStatsSnapshot, BlobProfile, BlobProfileRecorder, CaptureInput, CaptureOptions,
    CommittedSnapshot, PreloadReport, SnapshotEngine, SnapshotError, SnapshotExtentBacking,
    SnapshotLineage, SnapshotManifest,
};
use rvisor_worker_pager::{PagerClient, PagerClientBlobStore};

use crate::error::WardenError;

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

/// Object-safe live snapshot & lazy-backing introspection seam stored inside [`crate::runtime::RunningSandbox`].
pub(crate) trait LiveSnapshotOps: Send + Sync {
    fn snapshot_live(
        &self,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
    ) -> Result<CommittedSnapshot, WardenError>;

    fn backing_stats(&self) -> BackingStatsSnapshot;

    fn finish_blob_profile(&self) -> Option<BlobProfile>;

    fn sandbox_epoch(&self) -> u64;

    fn lineage(&self) -> SnapshotLineage;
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
    pub(crate) as_handle: Handle<AddressSpace>,
    pub(crate) as_raw_id: u64,
    /// Init task; its current address space (it changes on `execve`) is captured.
    pub(crate) init_task: Handle<Task>,
    pub(crate) vcpus: Arc<VcpuRegistry>,
    pub(crate) stw: StopTheWorldCoordinator,
    pub(crate) exited: Arc<AtomicBool>,
    pub(crate) teardown_gate: Arc<RwLock<bool>>,
    pub(crate) commit_gate: Arc<RwLock<()>>,
    pub(crate) lineage: Mutex<SnapshotLineage>,
    pub(crate) clock_rebase: ClockRebase,
    pub(crate) profile_recorder: Option<Arc<BlobProfileRecorder>>,
    pub(crate) backings: Vec<Arc<SnapshotExtentBacking>>,
}

impl<P: Platform + 'static> LiveSnapshotOps for LiveSnapshotState<P> {
    fn snapshot_live(
        &self,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
    ) -> Result<CommittedSnapshot, WardenError> {
        let mut lineage_guard = self.lineage.lock().unwrap_or_else(|e| e.into_inner());

        // Phase 1 (STW): acquire read gate, upgrade Weak<MmManager>, pause guest,
        // write-protect & freeze extents, capture live task regs/FP/restart state,
        // resume guest immediately, then drop `mm` and `gate` before hashing/uploading.
        let (frozen, _commit) = {
            if self.exited.load(Ordering::Acquire) {
                return Err(WardenError::SandboxExited);
            }
            let gate = self.teardown_gate.read().unwrap_or_else(|e| e.into_inner());
            if !*gate || self.exited.load(Ordering::Acquire) {
                return Err(WardenError::SandboxExited);
            }
            let Some(mm) = self.mm.upgrade() else {
                return Err(WardenError::SandboxExited);
            };
            let commit = self.commit_gate.read().unwrap_or_else(|e| e.into_inner());
            if self.tasks.alive_tasks().len() > 1 {
                return Err(multi_task_unsupported());
            }
            let as_handle = {
                let thread = self.quiescence.register();
                self.tasks
                    .task_handles(&thread, self.init_task)
                    .map_or(self.as_handle, |h| h.address_space)
            };
            let spaces = [(self.as_raw_id, as_handle)];
            let input = CaptureInput {
                tasks: &self.tasks,
                stw: &self.stw,
                quiescence: &self.quiescence,
                clock_rebase: Some(&self.clock_rebase),
                mm: Some(mm.as_ref()),
                address_spaces: &spaces,
                file_contents: &[],
                tables: &[],
                secrets_provider: None,
            };
            let vcpus = Arc::clone(&self.vcpus);
            let frozen =
                SnapshotEngine::prepare_snapshot_stw(&input, options, &lineage_guard, |task| {
                    vcpus.kick_task(task)
                })?;
            if frozen.live_tasks_count() == 0 {
                return Err(WardenError::SandboxExited);
            }
            if frozen.live_tasks_count() > 1 {
                return Err(multi_task_unsupported());
            }
            (frozen, commit)
        };

        // Phase 2 (world running): hash frozen extents, filter false dirt, pack blobs,
        // update persistent CoW ExtentTree, commit manifest, and release frozen holds.
        let committed = frozen.commit_to_store(store)?;
        *lineage_guard = committed.lineage.clone();
        Ok(committed)
    }

    fn backing_stats(&self) -> BackingStatsSnapshot {
        let mut total = BackingStatsSnapshot::default();
        for b in &self.backings {
            let s = b.stats();
            total.page_in_calls = total.page_in_calls.saturating_add(s.page_in_calls);
            total.pages_faulted = total.pages_faulted.saturating_add(s.pages_faulted);
            total.warm_cache_hits = total.warm_cache_hits.saturating_add(s.warm_cache_hits);
            total.blob_reads = total.blob_reads.saturating_add(s.blob_reads);
            total.bytes_read = total.bytes_read.saturating_add(s.bytes_read);
            total.zero_faults = total.zero_faults.saturating_add(s.zero_faults);
        }
        total
    }

    fn finish_blob_profile(&self) -> Option<BlobProfile> {
        self.profile_recorder.as_ref().map(|rec| rec.snapshot())
    }

    fn sandbox_epoch(&self) -> u64 {
        self.tasks.sandbox_epoch()
    }

    fn lineage(&self) -> SnapshotLineage {
        self.lineage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Capture freezes one address space and restore resumes one task, so a
/// sandbox with several tasks would be described wrongly (multi-process
/// snapshot is M3 work).
pub(crate) fn multi_task_unsupported() -> WardenError {
    WardenError::Snapshot(SnapshotError::InvalidArgument(
        "live snapshot of a sandbox with more than one task is not supported yet".into(),
    ))
}
