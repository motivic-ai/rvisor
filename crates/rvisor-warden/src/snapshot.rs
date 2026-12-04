//! Live sandbox snapshot capture and lazy restore wiring for `rvisor-warden`.
//!
//! Bridges [`rvisor_warden_snapshot::SnapshotEngine`] (S1/S3/S4/S5a/S5b + Issue #100
//! persistent CoW extent trees + `BlobProfile`) into [`crate::runtime::RunningSandbox`],
//! supporting any [`rvisor_blob::BlobStore`] — including `LocalDirStore`,
//! `rvisor_blob::FamilyArenaStore`, and `rvisor_worker_pager::PagerClientBlobStore`
//! over shared-memory `rvisor-ring` IPC.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobMeta, BlobStore, IndexEnvelope, LeafManifest};
use rvisor_kernel_abi::signal::{SIGKILL, SigInfo};
use rvisor_kernel_core::Platform;
use rvisor_kernel_core::kind::{AddressSpace, FileContent, FsContext};
use rvisor_kernel_fs::FdTable;
use rvisor_kernel_mm::MmManager;
use rvisor_kernel_sys::{Kernel, VcpuRegistry};
use rvisor_kernel_table::{Handle, QuiescenceDomain};
use rvisor_kernel_task::{
    ClockOffsets, StopTheWorldCoordinator, TaskResourceIds, TaskTables,
    ThreadGroupLifecycleSnapshot,
};
use rvisor_protocol::JobId;
use rvisor_warden_data::{DataSessionSnapshot, LeaseGuardian, RestoredDataSession};
use rvisor_warden_snapshot::{
    BackingStatsSnapshot, BlobProfile, BlobProfileRecorder, CaptureInput, CaptureOptions,
    CommittedSnapshot, GuestCpuFeatures, PreloadReport, SnapshotEngine, SnapshotError,
    SnapshotExtentBacking, SnapshotLineage, SnapshotManifest, SnapshotParts,
};
use rvisor_worker_pager::{PagerClient, PagerClientBlobStore};

use crate::error::WardenError;
use crate::fs_mount::{
    CONSOLE_FDS_KIND, CONSOLE_FDS_MOUNT_PATH, FsSnapshotGuard, PROC_META_KIND,
    PROC_META_MOUNT_PATH, RVFS_FS_KIND, RVFS_MOUNT_PATH, RVPT_TABLE_NAME, WardenDataFile,
};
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

/// Wrapper around a [`BlobStore`] that aborts subsequent Phase 2 writes once
/// `cancelled` is set (e.g. when the post-Phase-1 GPU resume hook fails).
struct CancellableBlobStore {
    inner: Arc<dyn BlobStore>,
    cancelled: Arc<AtomicBool>,
}

impl CancellableBlobStore {
    #[inline]
    fn check_cancelled(&self) -> Result<(), BlobError> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(BlobError::Io(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "snapshot Phase 2 aborted after post-Phase-1 hook failure",
            )));
        }
        Ok(())
    }
}

impl BlobStore for CancellableBlobStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.check_cancelled()?;
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn get_range_into(&self, id: &BlobId, offset: u64, dst: &mut [u8]) -> Result<(), BlobError> {
        self.inner.get_range_into(id, offset, dst)
    }

    fn ranges_are_local(&self) -> bool {
        self.inner.ranges_are_local()
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }

    fn store_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        self.check_cancelled()?;
        self.inner.store_leaf_manifest(id, manifest)
    }

    fn put_data(&self, data: &[u8]) -> Result<(BlobId, BlobMeta), BlobError> {
        self.check_cancelled()?;
        self.inner.put_data(data)
    }

    fn put_index(&self, env: &IndexEnvelope) -> Result<(BlobId, BlobMeta), BlobError> {
        self.check_cancelled()?;
        self.inner.put_index(env)
    }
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

enum CaptureContinuation<'a> {
    Live,
    LiveWithAfterPhase1 {
        after_phase1: &'a mut dyn FnMut() -> Result<(), String>,
        on_hook_failure: &'a mut dyn FnMut(),
    },
    End(&'a mut dyn FnMut(&CommittedSnapshot) -> bool),
}

impl<P: Platform + 'static> LiveSnapshotState<P> {
    fn capture(
        &self,
        store: &Arc<dyn BlobStore>,
        mut options: CaptureOptions,
        continuation: CaptureContinuation<'_>,
    ) -> LiveSnapshotWithHookOutcome {
        if let Err(err) = options.parts.validate() {
            return LiveSnapshotWithHookOutcome::Phase1Failed(WardenError::Snapshot(err));
        }
        if !options.parts.contains(SnapshotParts::MEMORY) {
            return LiveSnapshotWithHookOutcome::Phase1Failed(WardenError::Snapshot(
                SnapshotError::InvalidParts(
                    "live sandbox snapshots require SnapshotParts::MEMORY (FS_ONLY is unsupported)",
                ),
            ));
        }
        if options.guest_cpu.is_none() {
            options.guest_cpu = self.guest_cpu;
        }
        let is_ending = matches!(continuation, CaptureContinuation::End(_));
        options.allow_multitask_capture = true;
        options.world_stays_stopped_through_commit = is_ending;
        let mut lineage_guard = self.lineage.lock().unwrap_or_else(|e| e.into_inner());

        let (end_cb, after_phase1_hooks) = match continuation {
            CaptureContinuation::Live => (None, None),
            CaptureContinuation::LiveWithAfterPhase1 {
                after_phase1,
                on_hook_failure,
            } => (None, Some((after_phase1, on_hook_failure))),
            CaptureContinuation::End(end) => (Some(end), None),
        };

        enum Phase1Step<'a> {
            Frozen(
                Box<rvisor_warden_snapshot::FrozenSnapshot>,
                std::sync::RwLockReadGuard<'a, ()>,
            ),
            Committed(Box<CommittedSnapshot>),
        }

        // Phase 1 (STW): exclude host exec, upgrade Weak<MmManager>, pause guest,
        // resolve all live AddressSpaces *under STW* (preventing races with concurrent
        // exit, clone/fork, or `execve` AS swaps), write-protect & freeze extents,
        // capture `RVPT0002` task tree + `RVFS0001` VFS/FDs + `/proc` metadata +
        // `/run/rvisor` guestfs state, resume guest immediately, then drop `mm` and
        // `gate` before hashing/uploading.
        let phase1: Result<Phase1Step<'_>, WardenError> = (|| {
            if self.exited.load(Ordering::Acquire) {
                return Err(WardenError::SandboxExited);
            }
            // The supervisor owns a pipe reader and a completion channel on the
            // host. A checkpoint cannot restore either into another warden.
            let busy = || {
                WardenError::Snapshot(SnapshotError::UnsupportedTaskState(
                    "sandbox exec in progress; retry the snapshot after exec finishes",
                ))
            };
            let gate = match self.teardown_gate.try_write() {
                Ok(gate) => gate,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    return Err(if self.exited.load(Ordering::Acquire) {
                        WardenError::SandboxExited
                    } else {
                        busy()
                    });
                }
            };
            if self
                .kernel
                .upgrade()
                .is_some_and(|k| k.has_supervised_commands())
            {
                return Err(busy());
            }
            if !*gate || self.exited.load(Ordering::Acquire) {
                return Err(WardenError::SandboxExited);
            }
            crate::cpu_snapshot::check_host_can_capture_snapshot()?;
            let Some(mm) = self.mm.upgrade() else {
                return Err(WardenError::SandboxExited);
            };
            let commit = self.commit_gate.read().unwrap_or_else(|e| e.into_inner());
            if self.tasks.alive_tasks().is_empty() {
                return Err(WardenError::SandboxExited);
            }
            let quiesce_volumes = self.fs_guard.has_volumes()
                && end_cb.is_some()
                && options.parts.contains(SnapshotParts::FILESYSTEM);
            if self.fs_guard.has_volumes() && !quiesce_volumes {
                return Err(WardenError::Snapshot(SnapshotError::InvalidArgument(
                    "live snapshot refused: the sandbox has mounted shared volumes".into(),
                )));
            }
            let input = CaptureInput {
                tasks: &self.tasks,
                stw: &self.stw,
                quiescence: &self.quiescence,
                clock_rebase: Some(self.tasks.clock_rebase()),
                mm: Some(mm.as_ref()),
                address_spaces: &[],
                file_contents: &[],
                tables: &[],
                secrets_provider: None,
            };
            let _vdso_freeze = self.vdso.as_deref().map(GuestVdso::freeze_for_snapshot);
            let caller_supplied_guestfs = options.guestfs_state.is_some();
            let kick = |task| self.vcpus.kick_task(task);
            let mut stw_err: Option<WardenError> = None;
            let mut as_handle_to_raw_id: HashMap<Handle<AddressSpace>, u32> = HashMap::new();
            let capture_parts = options.parts;
            let mut image_root = None;
            let mut recall_pause = None;
            let mut volume_mounts_captured = Vec::new();
            let res = SnapshotEngine::prepare_snapshot_with_image_files(
                &input,
                options,
                &lineage_guard,
                kick,
                || {
                    if !quiesce_volumes {
                        self.fs_guard.check_for_parts(capture_parts)?;
                    }
                    let alive = self.tasks.alive_tasks();
                    if alive.is_empty() {
                        stw_err = Some(WardenError::SandboxExited);
                        return Err(SnapshotError::InvalidArgument(
                            "sandbox exited before STW".into(),
                        ));
                    }
                    let thread = self.quiescence.register();
                    let init_tg = self.tasks.init_thread_group();
                    let mut spaces: Vec<(u64, Handle<AddressSpace>)> = Vec::new();
                    let base_raw = (self.as_raw_id & u64::from(u32::MAX)).max(1) as u32;
                    let mut next_raw = base_raw.saturating_add(1);

                    // Put the init thread group's address space first under `base_raw` so
                    // single-space delta lineage stays stable across snapshots.
                    for &task_h in &alive {
                        let Some(meta) = self.tasks.task_meta(&thread, task_h) else {
                            continue;
                        };
                        if meta.thread_group != init_tg {
                            continue;
                        }
                        if let Some(handles) = self.tasks.task_handles(&thread, task_h)
                            && handles.address_space.is_valid()
                            && let std::collections::hash_map::Entry::Vacant(e) =
                                as_handle_to_raw_id.entry(handles.address_space)
                        {
                            e.insert(base_raw);
                            spaces.push((u64::from(base_raw), handles.address_space));
                            break;
                        }
                    }

                    for &task_h in &alive {
                        let Some(handles) = self.tasks.task_handles(&thread, task_h) else {
                            continue;
                        };
                        if !handles.address_space.is_valid() {
                            continue;
                        }
                        if let std::collections::hash_map::Entry::Vacant(e) =
                            as_handle_to_raw_id.entry(handles.address_space)
                        {
                            let raw_id = if spaces.is_empty() {
                                base_raw
                            } else {
                                let id = next_raw;
                                next_raw = next_raw.saturating_add(1);
                                id
                            };
                            e.insert(raw_id);
                            spaces.push((u64::from(raw_id), handles.address_space));
                        }
                    }

                    if spaces.is_empty() {
                        stw_err = Some(WardenError::SandboxExited);
                        return Err(SnapshotError::InvalidArgument(
                            "sandbox address space released before STW".into(),
                        ));
                    }
                    if quiesce_volumes {
                        recall_pause = self.fs_guard.pause_volume_recalls()?;
                        let kernel_opt = self.kernel.upgrade();
                        let mut vol_fs_ctxs: Vec<(u32, Handle<FsContext>)> = Vec::new();
                        let mut seen_ctxs: HashSet<Handle<FsContext>> = HashSet::new();
                        let mut vol_fd_tables_owned: Vec<(u32, Arc<FdTable>)> = Vec::new();
                        let mut seen_fds: HashSet<usize> = HashSet::new();
                        for &task_h in &alive {
                            if let Some(handles) = self.tasks.task_handles(&thread, task_h)
                                && handles.fs_context.is_valid()
                                && seen_ctxs.insert(handles.fs_context)
                            {
                                vol_fs_ctxs
                                    .push((vol_fs_ctxs.len() as u32 + 1, handles.fs_context));
                            }
                            if let Some(ft) =
                                kernel_opt.as_ref().and_then(|k| k.task_fd_table(task_h))
                                && seen_fds.insert(Arc::as_ptr(&ft) as usize)
                            {
                                vol_fd_tables_owned
                                    .push((vol_fd_tables_owned.len() as u32 + 1, ft));
                            }
                        }
                        let vol_fd_refs: Vec<(u32, &FdTable)> = vol_fd_tables_owned
                            .iter()
                            .map(|(id, ft)| (*id, ft.as_ref()))
                            .collect();
                        let mut mapped_fcs: Vec<Handle<FileContent>> = Vec::new();
                        for &(_, as_h) in &spaces {
                            if let Ok(vmas) = mm.list_vmas(as_h) {
                                for vma in vmas {
                                    if vma.file_content.is_valid() {
                                        mapped_fcs.push(vma.file_content);
                                    }
                                }
                            }
                        }
                        volume_mounts_captured = self.fs_guard.check_and_quiesce_volumes(
                            &vol_fs_ctxs,
                            &vol_fd_refs,
                            &mapped_fcs,
                        )?;
                        self.fs_guard
                            .check_for_parts_allow_quiesced_volumes(capture_parts)?;
                    }
                    let image_files = if capture_parts.contains(SnapshotParts::FILESYSTEM)
                        && let Some((id, files)) = self.fs_guard.export_image(&thread, store)?
                    {
                        image_root = Some(id);
                        files
                    } else {
                        Default::default()
                    };
                    Ok((spaces, image_files))
                },
            );
            let (mut frozen, stopped) = match res {
                Ok(pair) => pair,
                Err(err) => return Err(stw_err.unwrap_or(WardenError::Snapshot(err))),
            };
            if !volume_mounts_captured.is_empty() {
                frozen.set_volume_mounts(volume_mounts_captured);
            }

            // Capture `RVPT0002` (multi-thread/multi-process task tree) and `RVFS0001`
            // (mutable TmpFs + FsContexts + FdTables + pipes/eventfd/epoll + console FDs +
            // `/proc/<tgid>` metadata) while the world is still stopped under STW.
            let companion_start = rvisor_kernel_core::host().monotonic_nanos();
            let stw_capture_res: Result<(), SnapshotError> = (|| {
                let thread = self.quiescence.register();
                let kernel_opt = self.kernel.upgrade();

                let mut fs_ctx_to_id: HashMap<Handle<FsContext>, u32> = HashMap::new();
                let mut fs_contexts: Vec<(u32, Handle<FsContext>)> = Vec::new();
                let mut next_ctx_id: u32 = 1;

                let mut fd_ptr_to_id: HashMap<usize, u32> = HashMap::new();
                let mut fd_tables_owned: Vec<(u32, Arc<FdTable>)> = Vec::new();
                let mut next_ft_id: u32 = 1;

                // Hold the console pump's `io_lock` once across both `RVPT0002` and
                // `RVFS0001` capture (flushing any queued resize first) so no pump
                // event can mutate the PTY or deliver a signal between them. The signal
                // sink's delivery lock keeps a host notice from ending a stop meanwhile.
                let signal_delivery = self
                    .signal_delivery_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let tty_io_guard = self.fs_guard.quiesce_tty_for_snapshot(&thread);

                let task_tree = self
                    .tasks
                    .capture_task_tree_snapshot_stopped(&thread, |task_h, handles| {
                        #[cfg(test)]
                        if let Some(ref hook) = self.test_on_task_capture {
                            hook();
                        }
                        let address_space_id = as_handle_to_raw_id
                            .get(&handles.address_space)
                            .copied()
                            .unwrap_or(0);
                        let fs_context_id = if handles.fs_context.is_valid() {
                            *fs_ctx_to_id.entry(handles.fs_context).or_insert_with(|| {
                                let id = next_ctx_id;
                                next_ctx_id += 1;
                                fs_contexts.push((id, handles.fs_context));
                                id
                            })
                        } else {
                            0
                        };
                        let fd_table_id = kernel_opt
                            .as_ref()
                            .and_then(|k| k.task_fd_table(task_h))
                            .map_or(0, |ft| {
                                let ptr = Arc::as_ptr(&ft) as usize;
                                *fd_ptr_to_id.entry(ptr).or_insert_with(|| {
                                    let id = next_ft_id;
                                    next_ft_id += 1;
                                    fd_tables_owned.push((id, ft));
                                    id
                                })
                            });
                        TaskResourceIds {
                            address_space_id,
                            fs_context_id,
                            fd_table_id,
                        }
                    })
                    .map_err(|err| {
                        SnapshotError::InvalidArgument(format!(
                            "live snapshot RVPT0003 capture failed: {err}"
                        ))
                    })?;

                let mut tgid_space: HashMap<u32, Handle<AddressSpace>> = HashMap::new();
                for t in &task_tree.tasks {
                    if !tgid_space.contains_key(&t.tgid)
                        && let Some(th) = self.tasks.find_task_by_tid(t.tid)
                        && let Some(h) = self.tasks.task_handles(&thread, th)
                        && h.address_space.is_valid()
                    {
                        tgid_space.insert(t.tgid, h.address_space);
                    }
                }
                let live_tgids: Vec<(u32, Handle<AddressSpace>)> = task_tree
                    .thread_groups
                    .iter()
                    .filter(|tg| matches!(tg.lifecycle, ThreadGroupLifecycleSnapshot::Alive))
                    .map(|tg| {
                        (
                            tg.tgid,
                            tgid_space.get(&tg.tgid).copied().unwrap_or(Handle::INVALID),
                        )
                    })
                    .collect();

                let fd_table_refs: Vec<(u32, &FdTable)> = fd_tables_owned
                    .iter()
                    .map(|(id, ft)| (*id, ft.as_ref()))
                    .collect();

                if capture_parts.contains(rvisor_warden_snapshot::SnapshotParts::FILESYSTEM)
                    && let Some(vfs_blobs) = self.fs_guard.capture_vfs_and_proc_state(
                        &fs_contexts,
                        &fd_table_refs,
                        &live_tgids,
                    )?
                {
                    if let Some(root_blob) = image_root {
                        frozen.push_fs_root(rvisor_warden_snapshot::FsRootRef {
                            mount_path: "/".into(),
                            fs_kind: crate::fs_mount::RVIM_FS_KIND.into(),
                            root_blob,
                            lease_epoch: 0,
                        });
                    }
                    frozen.push_fs_root_blob(
                        RVFS_MOUNT_PATH,
                        RVFS_FS_KIND,
                        0,
                        vfs_blobs.rvfs_bytes,
                    );
                    frozen.push_fs_root_blob(
                        CONSOLE_FDS_MOUNT_PATH,
                        CONSOLE_FDS_KIND,
                        0,
                        vfs_blobs.console_fds_bytes,
                    );
                    frozen.push_fs_root_blob(
                        PROC_META_MOUNT_PATH,
                        PROC_META_KIND,
                        0,
                        vfs_blobs.proc_meta_bytes,
                    );
                }

                #[cfg(test)]
                if let Some(ref hook) = self.test_after_vfs_capture {
                    hook();
                }
                drop(tty_io_guard);
                drop(signal_delivery);

                // The guest's starting environment also applies to exec after a restore.
                if !self.exec_env.is_empty() {
                    frozen.push_fs_root_blob(
                        "/run/rvisor/exec-env",
                        crate::exec::EXEC_ENV_KIND,
                        0,
                        self.exec_env.clone(),
                    );
                }
                frozen.push_raw_table_blob(RVPT_TABLE_NAME, 0, 1, 0, task_tree.encode());

                if !caller_supplied_guestfs {
                    let guestfs_state = self.fs_guard.capture_guestfs_state(&self.tasks)?;
                    frozen.set_guestfs_state(guestfs_state);
                }
                Ok(())
            })();

            if let Err(err) = stw_capture_res {
                let _ = stopped.resume();
                return Err(WardenError::Snapshot(err));
            }

            frozen.add_stopped_time(
                rvisor_kernel_core::host()
                    .monotonic_nanos()
                    .saturating_sub(companion_start),
            );
            let Some(end) = end_cb else {
                let _ = stopped.resume();
                return Ok(Phase1Step::Frozen(Box::new(frozen), commit));
            };
            // Ending modes: the world stays stopped through the commit, and the guest is
            // killed before it resumes, so it never runs past the captured point.
            let commit_start = rvisor_kernel_core::host().monotonic_nanos();
            let mut committed = frozen.commit_to_store(store)?;
            committed.stats.stw_pause_ns = committed.stats.stw_pause_ns.saturating_add(
                rvisor_kernel_core::host()
                    .monotonic_nanos()
                    .saturating_sub(commit_start),
            );
            *lineage_guard = committed.lineage.clone();
            if end(&committed) {
                if let Some(pause) = recall_pause.take() {
                    pause.commit_and_stop();
                }
                let thread = self.quiescence.register();
                if let Some(k) = self.kernel.upgrade() {
                    k.kill_all(&thread);
                } else {
                    let tg = self.tasks.init_thread_group();
                    let _ = self
                        .tasks
                        .queue_group_signal(tg, SIGKILL, SigInfo::default(), &thread);
                }
            }
            drop(stopped);
            Ok(Phase1Step::Committed(Box::new(committed)))
        })();

        let (frozen, _commit) = match phase1 {
            Ok(Phase1Step::Frozen(frozen, commit)) => (*frozen, commit),
            Ok(Phase1Step::Committed(committed)) => {
                return LiveSnapshotWithHookOutcome::Committed(committed);
            }
            Err(err) => return LiveSnapshotWithHookOutcome::Phase1Failed(err),
        };

        // Phase 2 (world running): hash frozen extents, filter false dirt, pack blobs,
        // update persistent CoW ExtentTree, commit manifest, and release frozen holds.
        let Some((after_phase1, on_hook_failure)) = after_phase1_hooks else {
            return match frozen.commit_to_store(store) {
                Ok(committed) => {
                    *lineage_guard = committed.lineage.clone();
                    LiveSnapshotWithHookOutcome::Committed(Box::new(committed))
                }
                Err(err) => {
                    LiveSnapshotWithHookOutcome::Phase2FailedAfterHook(WardenError::Snapshot(err))
                }
            };
        };

        // Overlap `after_phase1` (e.g. GPU checkpoint resume) with Phase 2 blob
        // hashing and disk writes while keeping `lineage_guard` and `_commit`
        // held until both finish. If `after_phase1` fails, cancel subsequent
        // Phase 2 store writes immediately, invoke `on_hook_failure` (e.g. fence
        // & terminate), and discard any uncommitted result.
        let cancelled = Arc::new(AtomicBool::new(false));
        let commit_store: Arc<dyn BlobStore> = Arc::new(CancellableBlobStore {
            inner: Arc::clone(store),
            cancelled: Arc::clone(&cancelled),
        });
        let frozen_slot = Mutex::new(Some(frozen));
        let (hook_res, commit_res) = std::thread::scope(|scope| {
            let spawn_res = std::thread::Builder::new()
                .name("warden-snapshot-phase2".into())
                .spawn_scoped(scope, || {
                    let frozen = frozen_slot
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                        .expect("phase2 thread owns frozen snapshot");
                    frozen.commit_to_store(&commit_store)
                });
            match spawn_res {
                Ok(commit_handle) => {
                    let hook_res = after_phase1();
                    if hook_res.is_err() {
                        cancelled.store(true, Ordering::Release);
                        on_hook_failure();
                    }
                    let commit_res = commit_handle.join().unwrap_or_else(|_| {
                        Err(SnapshotError::InvalidArgument(
                            "snapshot Phase 2 commit thread panicked".into(),
                        ))
                    });
                    (hook_res, commit_res)
                }
                Err(_) => {
                    // Thread-exhaustion fallback: still run `after_phase1` before
                    // Phase 2 hashing/writes on the current thread.
                    let hook_res = after_phase1();
                    let frozen = frozen_slot.lock().unwrap_or_else(|e| e.into_inner()).take();
                    let commit_res = if hook_res.is_ok() {
                        match frozen {
                            Some(f) => f.commit_to_store(&commit_store),
                            None => Err(SnapshotError::InvalidArgument(
                                "frozen snapshot missing on Phase 2 fallback".into(),
                            )),
                        }
                    } else {
                        cancelled.store(true, Ordering::Release);
                        on_hook_failure();
                        drop(frozen);
                        Err(SnapshotError::InvalidArgument(
                            "snapshot Phase 2 aborted after post-Phase-1 hook failure".into(),
                        ))
                    };
                    (hook_res, commit_res)
                }
            }
        });

        match (hook_res, commit_res) {
            (Err(hook_err), _) => LiveSnapshotWithHookOutcome::HookFailed(hook_err),
            (Ok(()), Ok(committed)) => {
                *lineage_guard = committed.lineage.clone();
                LiveSnapshotWithHookOutcome::Committed(Box::new(committed))
            }
            (Ok(()), Err(err)) => {
                LiveSnapshotWithHookOutcome::Phase2FailedAfterHook(WardenError::Snapshot(err))
            }
        }
    }
}

impl<P: Platform + 'static> LiveSnapshotOps for LiveSnapshotState<P> {
    fn snapshot_live(
        &self,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
    ) -> Result<CommittedSnapshot, WardenError> {
        match self.capture(store, options, CaptureContinuation::Live) {
            LiveSnapshotWithHookOutcome::Committed(committed) => Ok(*committed),
            LiveSnapshotWithHookOutcome::Phase1Failed(err)
            | LiveSnapshotWithHookOutcome::Phase2FailedAfterHook(err) => Err(err),
            LiveSnapshotWithHookOutcome::HookFailed(msg) => Err(WardenError::Internal(msg)),
        }
    }

    fn snapshot_live_with_after_phase1(
        &self,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
        after_phase1: &mut dyn FnMut() -> Result<(), String>,
        on_hook_failure: &mut dyn FnMut(),
    ) -> LiveSnapshotWithHookOutcome {
        self.capture(
            store,
            options,
            CaptureContinuation::LiveWithAfterPhase1 {
                after_phase1,
                on_hook_failure,
            },
        )
    }

    fn snapshot_and_end(
        &self,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
        end: &mut dyn FnMut(&CommittedSnapshot) -> bool,
    ) -> Result<CommittedSnapshot, WardenError> {
        match self.capture(store, options, CaptureContinuation::End(end)) {
            LiveSnapshotWithHookOutcome::Committed(committed) => Ok(*committed),
            LiveSnapshotWithHookOutcome::Phase1Failed(err)
            | LiveSnapshotWithHookOutcome::Phase2FailedAfterHook(err) => Err(err),
            LiveSnapshotWithHookOutcome::HookFailed(msg) => Err(WardenError::Internal(msg)),
        }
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

    fn guest_cpu(&self) -> Option<GuestCpuFeatures> {
        self.guest_cpu
    }

    fn fatal_error(&self) -> Option<String> {
        let kernel = self.kernel.upgrade()?;
        kernel.fatal_error().map(|err| format!("{err:?}"))
    }

    fn has_mounted_volumes(&self) -> bool {
        self.fs_guard.has_volumes()
    }
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicU8, AtomicU64};
    use std::collections::HashMap;

    use rvisor_blob::MemoryStore;
    use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
    use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
    use rvisor_kernel_core::{
        DirtyFrames, Exit, GuestRange, Host, HostError, HostRegion, MapSource, PlatformCaps,
        PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId, with_scoped_host,
    };
    use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
    use rvisor_kernel_mm::MmConfig;
    use rvisor_kernel_table::TableSet;
    use rvisor_protocol::HostArch;
    use rvisor_warden_snapshot::SnapshotMode;

    use super::*;

    #[repr(C, align(4096))]
    struct WardenTestPage([AtomicU8; PAGE_SIZE]);

    struct WardenUnitHost {
        next_id: AtomicU64,
        regions: Mutex<HashMap<RegionId, Arc<Vec<WardenTestPage>>>>,
    }

    impl Host for WardenUnitHost {
        fn page_size(&self) -> usize {
            PAGE_SIZE
        }
        fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
            let count = len.div_ceil(PAGE_SIZE);
            let mut pages = Vec::with_capacity(count);
            for _ in 0..count {
                pages.push(WardenTestPage([const { AtomicU8::new(0) }; PAGE_SIZE]));
            }
            let arc = Arc::new(pages);
            let base = arc.as_ptr().expose_provenance();
            let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
            self.regions.lock().unwrap().insert(id, arc);
            Ok(HostRegion {
                id,
                base,
                len: count * PAGE_SIZE,
            })
        }
        fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
            self.alloc_region(len)
        }
        fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
            Err(HostError::Unsupported)
        }
        fn release_region(&self, region: RegionId) -> Result<(), HostError> {
            self.regions.lock().unwrap().remove(&region);
            Ok(())
        }
        fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
            Ok(())
        }
        fn dirty_pages(
            &self,
            _: RegionId,
            _: usize,
            _: usize,
            bitmap_out: &mut [u64],
        ) -> Result<usize, HostError> {
            bitmap_out.fill(0);
            Ok(0)
        }
        fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
            buf.fill(0);
            Ok(())
        }
        fn monotonic_nanos(&self) -> u64 {
            1000
        }
        fn boottime_nanos(&self) -> u64 {
            1000
        }
        fn realtime_nanos(&self) -> u64 {
            1000
        }
        fn write_console(&self, _: &[u8]) {}
    }

    #[derive(Default)]
    struct DummyPlatform {
        on_kick: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    }
    impl Platform for DummyPlatform {
        fn caps(&self) -> PlatformCaps {
            PlatformCaps {
                arch: ArchKind::Arm64,
                cpu_feature_masking: false,
                native_dirty_tracking: false,
                precise_fault_access: true,
                device_mapping: false,
                vcpu_thread_movable: true,
                fp_state: Arm64::DEFAULT_FP_LAYOUT,
            }
        }
        fn layout(&self) -> AddressSpaceLayout {
            ARM64_LAYOUT
        }
        fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
            Ok(SpaceId(1))
        }
        fn destroy_address_space(&self, _: SpaceId) -> Result<(), PlatformError> {
            Ok(())
        }
        fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
            Ok(cfg.id)
        }
        fn destroy_vcpu(&self, _: VcpuId) -> Result<(), PlatformError> {
            Ok(())
        }
        fn map(
            &self,
            _: SpaceId,
            _: GuestRange,
            _: MapSource,
            _: Prot,
        ) -> Result<(), PlatformError> {
            Ok(())
        }
        fn protect(&self, _: SpaceId, _: GuestRange, _: Prot) -> Result<(), PlatformError> {
            Ok(())
        }
        fn unmap(&self, _: SpaceId, _: GuestRange) -> Result<(), PlatformError> {
            Ok(())
        }
        fn run(&self, _: VcpuId, _: SpaceId, _: &mut Regs) -> Result<Exit, PlatformError> {
            Ok(Exit::Syscall)
        }
        fn get_fp_state(&self, _: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
            out.fill(0);
            Ok(())
        }
        fn set_fp_state(&self, _: VcpuId, _: &[u8]) -> Result<(), PlatformError> {
            Ok(())
        }
        fn kick(&self, _: VcpuId) -> Result<(), PlatformError> {
            if let Some(probe) = self.on_kick.get() {
                probe();
            }
            Ok(())
        }
        fn set_dirty_tracking(&self, _: bool) -> Result<(), PlatformError> {
            Err(PlatformError::Unsupported)
        }
        fn take_dirty(&self) -> Option<DirtyFrames> {
            None
        }
    }

    #[test]
    fn snapshot_live_rejects_fs_only_with_snapshot_error() {
        static HOST: std::sync::OnceLock<WardenUnitHost> = std::sync::OnceLock::new();
        let host = HOST.get_or_init(|| WardenUnitHost {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
        });
        with_scoped_host(host, || {
            let q = QuiescenceDomain::new();
            let ts = TableSet::new(Arc::clone(&q));
            let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
            let plat = Arc::new(DummyPlatform::default());
            let mm = Arc::new(
                MmManager::new(
                    &ts,
                    Arc::new(ExtentPool::new()),
                    Arc::clone(&plat),
                    MmConfig::default(),
                )
                .unwrap(),
            );
            let reg = q.register();
            let as_h = mm.create_address_space(&reg).unwrap();

            let state = LiveSnapshotState {
                tasks,
                quiescence: Arc::clone(&q),
                mm: Arc::downgrade(&mm),
                kernel: Weak::new(),
                as_raw_id: 1,
                vcpus: rvisor_kernel_sys::VcpuRegistry::new(plat),
                stw: StopTheWorldCoordinator::new(),
                exited: Arc::new(AtomicBool::new(false)),
                teardown_gate: Arc::new(RwLock::new(true)),
                commit_gate: Arc::new(RwLock::new(())),
                lineage: Mutex::new(SnapshotLineage::new()),
                vdso: None,
                profile_recorder: None,
                backings: Vec::new(),
                signal_delivery_lock: Arc::default(),
                fs_guard: FsSnapshotGuard::detached(),
                exec_env: Vec::new(),
                guest_cpu: None,
                test_on_task_capture: None,
                test_after_vfs_capture: None,
            };

            let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
            let err = state
                .snapshot_live(
                    &store,
                    CaptureOptions::filesystem_only(
                        JobId::new(1, 1),
                        HostArch::Arm64,
                        SnapshotMode::Delta,
                    ),
                )
                .expect_err("FS_ONLY must be rejected by snapshot_live");
            assert!(
                matches!(err, WardenError::Snapshot(SnapshotError::InvalidParts(_))),
                "expected SnapshotError::InvalidParts, got {err:?}"
            );

            // Unknown parts bits also rejected cleanly before STW.
            let mut bad_parts = CaptureOptions::durable_delta(JobId::new(1, 1), HostArch::Arm64);
            bad_parts.parts = SnapshotParts(SnapshotParts::FS_AND_MEMORY.0 | (1 << 12));
            let err2 = state
                .snapshot_live(&store, bad_parts)
                .expect_err("unknown parts bits must be rejected");
            assert!(matches!(
                err2,
                WardenError::Snapshot(SnapshotError::InvalidParts(_))
            ));

            mm.destroy_address_space(&reg, as_h).unwrap();
        });
    }

    #[test]
    fn snapshot_live_and_end_return_sandbox_exited_after_as_destroyed_before_teardown_gate() {
        static HOST: std::sync::OnceLock<WardenUnitHost> = std::sync::OnceLock::new();
        let host = HOST.get_or_init(|| WardenUnitHost {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
        });
        with_scoped_host(host, || {
            let q = QuiescenceDomain::new();
            let ts = TableSet::new(Arc::clone(&q));
            let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
            let plat = Arc::new(DummyPlatform::default());
            let mm = Arc::new(
                MmManager::new(
                    &ts,
                    Arc::new(ExtentPool::new()),
                    Arc::clone(&plat),
                    MmConfig::default(),
                )
                .unwrap(),
            );
            let reg = q.register();
            let as_h = mm.create_address_space(&reg).unwrap();
            // Simulate the exact race window from Issue #483: `Kernel::finish_task`
            // has already released the guest's address space and exited the init task
            // (0 alive tasks), while `runner_exited` is still false and `teardown_gate`
            // is still open.
            mm.destroy_address_space(&reg, as_h).unwrap();
            drop(reg);

            let state = LiveSnapshotState {
                tasks,
                quiescence: Arc::clone(&q),
                mm: Arc::downgrade(&mm),
                kernel: Weak::new(),
                as_raw_id: 1,
                vcpus: rvisor_kernel_sys::VcpuRegistry::new(plat),
                stw: StopTheWorldCoordinator::new(),
                exited: Arc::new(AtomicBool::new(false)),
                teardown_gate: Arc::new(RwLock::new(true)),
                commit_gate: Arc::new(RwLock::new(())),
                lineage: Mutex::new(SnapshotLineage::new()),
                vdso: None,
                profile_recorder: None,
                backings: Vec::new(),
                signal_delivery_lock: Arc::default(),
                fs_guard: FsSnapshotGuard::detached(),
                exec_env: Vec::new(),
                guest_cpu: None,
                test_on_task_capture: None,
                test_after_vfs_capture: None,
            };

            let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
            let opts = CaptureOptions::durable_delta(JobId::new(1, 2), HostArch::Arm64);
            let err = state
                .snapshot_live(&store, opts.clone())
                .expect_err("snapshot_live after task exit must return SandboxExited");
            assert!(
                matches!(err, WardenError::SandboxExited),
                "expected WardenError::SandboxExited, got {err:?}"
            );

            let err_end = state
                .snapshot_and_end(&store, opts, &mut |_| true)
                .expect_err("snapshot_and_end after task exit must return SandboxExited");
            assert!(
                matches!(err_end, WardenError::SandboxExited),
                "expected WardenError::SandboxExited, got {err_end:?}"
            );
        });
    }

    #[test]
    fn snapshot_holds_tty_io_lock_across_task_and_vfs_capture_and_flushes_resize() {
        use std::sync::mpsc;

        use rvisor_kernel_abi::signal::{KernelSigAction, SIGWINCH};
        use rvisor_kernel_fs::{
            DevFs, DevPtsFs, MountFlags, OpenFlags, PtyIoctl, TmpFs, TmpFsConfig, Vfs, VfsSnapshot,
            Winsize,
        };
        use rvisor_kernel_task::{TaskHandleSet, TaskTreeSnapshot};
        use rvisor_warden_snapshot::{SnapshotManifest, TableImageIndex};

        use crate::tty::{TtySize, TtySnapshotQuiesce};

        static HOST: std::sync::OnceLock<WardenUnitHost> = std::sync::OnceLock::new();
        let host = HOST.get_or_init(|| WardenUnitHost {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
        });
        with_scoped_host(host, || {
            let q = QuiescenceDomain::new();
            let ts = TableSet::new(Arc::clone(&q));
            let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
            let plat = Arc::new(DummyPlatform::default());
            let mm = Arc::new(
                MmManager::new(
                    &ts,
                    Arc::new(ExtentPool::new()),
                    Arc::clone(&plat),
                    MmConfig::default(),
                )
                .unwrap(),
            );
            let reg = q.register();
            let as_h = mm.create_address_space(&reg).unwrap();

            // Build a VFS with `/dev/ptmx` + `/dev/pts`, an external console PTY master,
            // and a guest slave FD, without spawning a background pump thread.
            let vfs = Vfs::with_tasks(Arc::clone(&tasks)).unwrap();
            let root = TmpFs::new(
                Arc::clone(&q),
                &reg,
                TmpFsConfig::default(),
                Arc::clone(vfs.mem_store()),
            )
            .unwrap();
            vfs.mount_root(&reg, root.filesystem(), MountFlags::EMPTY)
                .unwrap();
            let fs_ctx = vfs.create_root_fs_context(&reg, 0).unwrap();
            vfs.mkdir(&reg, fs_ctx, b"/dev", 0o755).unwrap();
            let devfs = DevFs::new(Arc::clone(&q), &reg).unwrap();
            vfs.mount_at(
                &reg,
                fs_ctx,
                b"/dev",
                devfs.filesystem(),
                MountFlags::RDONLY,
            )
            .unwrap();
            let devpts = DevPtsFs::new(Arc::clone(&q), &reg, vfs.pty_registry()).unwrap();
            vfs.mount_at(
                &reg,
                fs_ctx,
                b"/dev/pts",
                devpts.filesystem(),
                MountFlags::EMPTY,
            )
            .unwrap();

            let master_fds = Arc::new(FdTable::new(4));
            let guest_fds = Arc::new(FdTable::with_default_limit());
            vfs.open(
                &reg,
                fs_ctx,
                &master_fds,
                b"/dev/ptmx",
                OpenFlags::RDWR | OpenFlags::NONBLOCK,
                0,
            )
            .unwrap();
            let (pty_id, _) = vfs.pty_of_fd(&reg, &master_fds, 0).unwrap();
            vfs.pty_ioctl(&reg, &master_fds, 0, PtyIoctl::TiocSPtlck(false))
                .unwrap();
            vfs.pty_ioctl(
                &reg,
                &master_fds,
                0,
                PtyIoctl::TiocSWinsz(Winsize {
                    ws_row: 24,
                    ws_col: 80,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                }),
            )
            .unwrap();
            vfs.open(&reg, fs_ctx, &guest_fds, b"/dev/pts/0", OpenFlags::RDWR, 0)
                .unwrap();
            vfs.set_controlling_tty(fs_ctx, Some(pty_id)).unwrap();

            let spawned = tasks
                .spawn_init_process(
                    &reg,
                    TaskHandleSet {
                        address_space: as_h,
                        fs_context: fs_ctx,
                        ..TaskHandleSet::default()
                    },
                )
                .unwrap();
            // Install a caught SIGWINCH handler so `kill_process_group(SIGWINCH)` queues
            // a pending signal onto the init thread group rather than dropping it as SIG_DFL.
            tasks
                .sigaction(
                    spawned.thread_group,
                    SIGWINCH,
                    Some(KernelSigAction {
                        handler: 0x1000,
                        ..KernelSigAction::default()
                    }),
                    &reg,
                )
                .unwrap();
            vfs.pty_registry()
                .set_session(pty_id, spawned.tgid, spawned.tgid as i32)
                .unwrap();

            // Queue a resize in `PumpWake` with no pump thread running so it is guaranteed
            // to still be pending when `snapshot_live` begins.
            let (quiesce, tty_handle, io_lock) =
                TtySnapshotQuiesce::from_parts_for_test(&master_fds);
            tty_handle.resize(TtySize {
                rows: 44,
                cols: 123,
            });

            // Helper thread probes `io_lock.try_lock()` from a distinct thread on demand
            // (portable across all Mutex implementations, zero sleeps or timing assumptions).
            let (req_tx, req_rx) = mpsc::channel::<()>();
            let (rep_tx, rep_rx) = mpsc::channel::<bool>();
            let probe_lock = Arc::clone(&io_lock);
            let probe_thread = std::thread::spawn(move || {
                while req_rx.recv().is_ok() {
                    let is_held = probe_lock.try_lock().is_err();
                    let _ = rep_tx.send(is_held);
                }
            });
            let probe_held = {
                let req_tx = Arc::new(Mutex::new((req_tx, rep_rx)));
                Arc::new(move || {
                    let g = req_tx.lock().unwrap();
                    g.0.send(()).unwrap();
                    g.1.recv().unwrap()
                })
            };

            assert!(
                !probe_held(),
                "io_lock must be unlocked before snapshot_live starts"
            );

            let task_saw_locked = Arc::new(AtomicBool::new(false));
            let vfs_saw_locked = Arc::new(AtomicBool::new(false));
            let on_task = {
                let probe = Arc::clone(&probe_held);
                let flag = Arc::clone(&task_saw_locked);
                Arc::new(move || {
                    flag.store(probe(), Ordering::SeqCst);
                })
            };
            let after_vfs = {
                let probe = Arc::clone(&probe_held);
                let flag = Arc::clone(&vfs_saw_locked);
                Arc::new(move || {
                    flag.store(probe(), Ordering::SeqCst);
                })
            };

            let task_done = Arc::new(AtomicBool::new(false));
            let vcpu_done = Arc::clone(&task_done);
            let vcpu_tasks = Arc::clone(&tasks);
            let vcpu_q = Arc::clone(&q);
            let mut vcpu_owner = Some(spawned.owner);
            let vcpu_thread = std::thread::spawn(move || {
                with_scoped_host(host, || {
                    let mut vcpu_reg = vcpu_q.register();
                    let mut owner = vcpu_owner.take().unwrap();
                    while !vcpu_done.load(Ordering::Acquire) {
                        let (o, _) = vcpu_tasks.park_if_stop_requested(owner, &mut vcpu_reg);
                        owner = o;
                        std::thread::yield_now();
                    }
                    owner
                })
            });

            // Drop the setup registration before STW so no extra online thread exists.
            drop(reg);

            let state = LiveSnapshotState {
                tasks: Arc::clone(&tasks),
                quiescence: Arc::clone(&q),
                mm: Arc::downgrade(&mm),
                kernel: Weak::new(),
                as_raw_id: 1,
                vcpus: rvisor_kernel_sys::VcpuRegistry::new(plat),
                stw: StopTheWorldCoordinator::new(),
                exited: Arc::new(AtomicBool::new(false)),
                teardown_gate: Arc::new(RwLock::new(true)),
                commit_gate: Arc::new(RwLock::new(())),
                lineage: Mutex::new(SnapshotLineage::new()),
                vdso: None,
                profile_recorder: None,
                backings: Vec::new(),
                signal_delivery_lock: Arc::default(),
                fs_guard: FsSnapshotGuard::with_tty_quiesce_for_test(
                    &vfs, fs_ctx, &guest_fds, pty_id, quiesce,
                ),
                guest_cpu: None,
                exec_env: Vec::new(),
                test_on_task_capture: Some(on_task),
                test_after_vfs_capture: Some(after_vfs),
            };

            let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
            let committed = state
                .snapshot_live(
                    &store,
                    CaptureOptions::durable_full(JobId::new(1, 3), HostArch::Arm64),
                )
                .expect("snapshot_live with tty quiesce");

            assert!(
                task_saw_locked.load(Ordering::SeqCst),
                "io_lock must already be held during RVPT0002 task tree capture"
            );
            assert!(
                vfs_saw_locked.load(Ordering::SeqCst),
                "io_lock must remain held through RVFS0001 VFS capture"
            );
            assert!(
                !probe_held(),
                "io_lock must be released after snapshot_live finishes"
            );

            // Verify the queued resize (44x123) was applied under io_lock before RVPT0002
            // and RVFS0001 capture: both winsize and SIGWINCH must appear in the snapshot.
            let manifest_bytes = store.get_verified(&committed.manifest_id).unwrap();
            let manifest = SnapshotManifest::decode(&manifest_bytes).unwrap();

            let rvfs_ref = manifest
                .fs_roots
                .iter()
                .find(|r| r.fs_kind == RVFS_FS_KIND)
                .expect("RVFS0001 entry");
            let rvfs = VfsSnapshot::decode(&store.get_verified(&rvfs_ref.root_blob).unwrap())
                .expect("decode RVFS0001");
            assert_eq!(rvfs.ptys.len(), 1);
            let ws = Winsize::from_linux_bytes(&rvfs.ptys[0].winsize);
            assert_eq!((ws.ws_row, ws.ws_col), (44, 123));

            let rvpt_ref = manifest
                .table_entries
                .iter()
                .find(|t| t.table_name == RVPT_TABLE_NAME)
                .expect("RVPT0002 entry");
            let rvpt_bytes = TableImageIndex::load_from(store.as_ref(), &rvpt_ref.image_blob)
                .expect("load RVPT0002 table index")
                .load_base_bytes(store.as_ref())
                .expect("load RVPT0002 base bytes");
            let rvpt = TaskTreeSnapshot::decode(&rvpt_bytes).expect("decode RVPT0002");
            assert!(
                rvpt.thread_groups[0]
                    .group_pending
                    .iter()
                    .any(|s| s.signo == SIGWINCH),
                "expected pending SIGWINCH from flushed resize in RVPT0002, got {:?}",
                rvpt.thread_groups[0].group_pending
            );

            task_done.store(true, Ordering::Release);
            let _owner = vcpu_thread.join().unwrap();
            let reg = q.register();
            drop(state);
            drop(probe_held);
            let _ = probe_thread.join();
            vfs.close_all_fds(&reg, &guest_fds);
            vfs.close_all_fds(&reg, &master_fds);
            vfs.unpin_fs_context(&reg, fs_ctx);
            mm.destroy_address_space(&reg, as_h).unwrap();
        });
    }

    #[test]
    fn snapshot_excludes_maintenance_continue() {
        use crate::fs_mount::{SandboxFs, WeakMmHost};
        use crate::guestfs_bridge::WardenGuestSignalSink;
        use rvisor_kernel_abi::signal::{SIGCHLD, SIGCONT, SIGSTOP, SigSet};
        use rvisor_kernel_table::DeferredList;
        use rvisor_kernel_task::{
            CLD_CONTINUED, CLD_STOPPED, ForkOptions, TaskHandleSet, TaskTreeSnapshot,
            WAIT_EVENT_CONTINUED, WCONTINUED, WUNTRACED, WaitChildError,
        };
        use rvisor_warden_guestfs::{EventKey, MaintenanceKind};
        use rvisor_warden_snapshot::TableImageIndex;
        use std::sync::{Once, mpsc};
        use std::thread;
        use std::time::{Duration, Instant};

        crate::runtime::ensure_host_initialized();
        let q = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
        let mut reg = q.register();
        let plat = Arc::new(DummyPlatform::default());
        let mm = Arc::new(
            MmManager::new(
                &TableSet::new(Arc::clone(&q)),
                Arc::new(ExtentPool::new()),
                Arc::clone(&plat),
                MmConfig::default(),
            )
            .unwrap(),
        );
        let space = mm.create_address_space(&reg).unwrap();
        let fs = SandboxFs::build(
            &reg,
            &tasks,
            Arc::new(WeakMmHost(Arc::downgrade(&mm))),
            Default::default(),
        )
        .unwrap();
        let handles = TaskHandleSet {
            address_space: space,
            fs_context: fs.fs_ctx(),
            ..Default::default()
        };
        let mut parent = tasks.spawn_init_process(&reg, handles).unwrap();
        let child = tasks
            .fork_process(
                &parent.owner,
                ForkOptions {
                    handles,
                    ..Default::default()
                },
                &reg,
            )
            .unwrap();
        let chld = SigSet::of(SIGCHLD);
        tasks.set_blocked_mask(&mut parent.owner, chld);
        tasks.notify_group_stopped(child.thread_group, SIGSTOP, &reg);
        let mut deferred = DeferredList::new();
        let pid = child.tgid as i32;
        tasks
            .wait_for_child(&parent.owner, pid, WUNTRACED, &mut reg, &mut deferred)
            .unwrap()
            .unwrap();
        assert_eq!(
            tasks
                .dequeue_signal_in_set(&parent.owner, &reg, chld)
                .unwrap()
                .code,
            CLD_STOPPED
        );

        let vcpus = VcpuRegistry::new(plat.clone());
        vcpus.insert(child.task, VcpuId(1));
        let sink =
            WardenGuestSignalSink::new(Arc::downgrade(&tasks), Arc::clone(&q), Arc::clone(&vcpus));
        let lock = Arc::clone(&sink.delivery_lock);
        fs.guestfs().set_signal_sink(Some(sink));
        fs.guestfs()
            .register_event_signal(child.thread_group, EventKey::Maintenance, SIGCONT)
            .unwrap();
        let capture_thread = thread::current().id();
        let kick_lock = Arc::clone(&lock);
        let delivery_kicks = Arc::new(AtomicU64::new(0));
        let kicks = Arc::clone(&delivery_kicks);
        plat.on_kick
            .set(Box::new(move || {
                if thread::current().id() != capture_thread {
                    let held = thread::scope(|s| {
                        s.spawn(|| kick_lock.try_lock().is_err()).join().unwrap()
                    });
                    if held {
                        kicks.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }))
            .ok()
            .unwrap();

        let mut state = LiveSnapshotState {
            tasks: Arc::clone(&tasks),
            quiescence: Arc::clone(&q),
            mm: Arc::downgrade(&mm),
            kernel: Weak::new(),
            as_raw_id: 1,
            vcpus,
            stw: StopTheWorldCoordinator::new(),
            exited: Arc::new(AtomicBool::new(false)),
            teardown_gate: Arc::new(RwLock::new(true)),
            commit_gate: Arc::new(RwLock::new(())),
            lineage: Mutex::new(SnapshotLineage::new()),
            vdso: None,
            profile_recorder: None,
            backings: Vec::new(),
            fs_guard: fs.snapshot_guard(),
            signal_delivery_lock: Arc::clone(&lock),
            exec_env: Vec::new(),
            guest_cpu: None,
            test_on_task_capture: None,
            test_after_vfs_capture: None,
        };
        let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
        let options = CaptureOptions::durable_full(JobId::new(1, 3), HostArch::Arm64);
        let parent_task = parent.task;
        let wait_bound = Duration::from_secs(10);
        let abort_runners = AtomicBool::new(false);
        struct AbortRunnersOnDrop<'a>(&'a AtomicBool);
        impl Drop for AbortRunnersOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let park = |mut owner| {
            let mut reg = q.register();
            let deadline = Instant::now() + wait_bound;
            loop {
                if abort_runners.load(Ordering::Acquire) {
                    break;
                }
                let parked;
                (owner, parked) = tasks.park_if_stop_requested(owner, &mut reg);
                if parked {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "runner did not observe a stop request within {wait_bound:?}"
                );
                thread::yield_now();
            }
            owner
        };
        thread::scope(|s| {
            // Unblock runner park loops if an assertion panics mid-loop so
            // thread::scope never hangs waiting for a second stop-the-world.
            let _abort_guard = AbortRunnersOnDrop(&abort_runners);
            // One capture before the continue and one after, before the parent collects it.
            let parent_runner = s.spawn(|| {
                let mut reg = q.register();
                assert_eq!(
                    tasks.wait_for_child(
                        &parent.owner,
                        pid,
                        WCONTINUED,
                        &mut reg,
                        &mut DeferredList::new()
                    ),
                    Err(WaitChildError::InterruptedForStop)
                );
                park(park(parent.owner))
            });
            let child_runner = s.spawn(|| park(park(child.owner)));
            let wait_deadline = Instant::now() + wait_bound;
            while !tasks.waiters().is_in_interruptible_wait(parent_task) {
                assert!(
                    Instant::now() < wait_deadline,
                    "parent did not enter interruptible wait within {wait_bound:?}"
                );
                thread::yield_now();
            }

            for stopped in [true, false] {
                let (start, run) = mpsc::channel();
                let (ready, probe) = mpsc::channel();
                let guestfs = fs.guestfs();
                let lock = &lock;
                let sender = s.spawn(move || {
                    match run.recv_timeout(wait_bound) {
                        Ok(()) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            panic!("sender did not receive start signal within {wait_bound:?}");
                        }
                    }
                    let held = lock.try_lock().is_err();
                    if held {
                        let _ = ready.send(());
                    }
                    guestfs
                        .publish_maintenance("continue", MaintenanceKind::Pause, u64::MAX)
                        .unwrap();
                    if !held {
                        let _ = ready.send(());
                    }
                });
                let once = Once::new();
                let probe = Mutex::new(probe);
                state.test_on_task_capture = Some(Arc::new(move || {
                    once.call_once(|| {
                        start.send(()).unwrap();
                        probe
                            .lock()
                            .unwrap()
                            .recv_timeout(wait_bound)
                            .expect("sender probe timed out during task capture");
                    })
                }));
                let vfs_locked = Arc::new(AtomicBool::new(false));
                let saw_vfs = Arc::clone(&vfs_locked);
                let vfs_lock = Arc::clone(lock);
                state.test_after_vfs_capture = Some(Arc::new(move || {
                    let held =
                        thread::scope(|s| s.spawn(|| vfs_lock.try_lock().is_err()).join().unwrap());
                    saw_vfs.store(held, Ordering::Relaxed);
                }));
                let image = state.snapshot_live(&store, options.clone());
                state.test_on_task_capture = None;
                state.test_after_vfs_capture = None;
                sender.join().unwrap();
                if stopped {
                    assert!(
                        matches!(image, Err(WardenError::Snapshot(SnapshotError::InvalidArgument(ref s))) if s.contains("thread group is stopped by a job-control signal")),
                        "{image:?}"
                    );
                } else {
                    let manifest = image.unwrap().manifest;
                    assert!(vfs_locked.load(Ordering::Relaxed));
                    assert!(manifest.fs_roots.iter().any(|r| r.fs_kind == RVFS_FS_KIND));
                    let entry = manifest
                        .table_entries
                        .iter()
                        .find(|e| e.table_name == RVPT_TABLE_NAME)
                        .unwrap();
                    let bytes = TableImageIndex::load_from(store.as_ref(), &entry.image_blob)
                        .unwrap()
                        .load_base_bytes(store.as_ref())
                        .unwrap();
                    let tree = TaskTreeSnapshot::decode(&bytes).unwrap();
                    assert_eq!(tree.thread_groups[1].wait_event_flags, WAIT_EVENT_CONTINUED);
                    let pending = &tree.thread_groups[0].group_pending;
                    assert_eq!(pending.len(), 1);
                    assert_eq!(
                        (pending[0].signo, pending[0].code),
                        (SIGCHLD, CLD_CONTINUED)
                    );
                }
            }
            let owner = parent_runner.join().unwrap();
            child_runner.join().unwrap();
            let event = tasks
                .wait_for_child(&owner, pid, WCONTINUED, &mut reg, &mut deferred)
                .unwrap()
                .unwrap();
            assert_eq!((event.pid, event.wstatus), (child.tgid, 0xffff));
        });
        assert_eq!(
            delivery_kicks.load(Ordering::Relaxed),
            2,
            "hold the delivery lock through each kick"
        );
        fs.teardown(&reg);
        mm.destroy_address_space(&reg, space).unwrap();
    }

    #[test]
    fn snapshot_live_refuses_volumes_before_stop_the_world() {
        static HOST: std::sync::OnceLock<WardenUnitHost> = std::sync::OnceLock::new();
        let host = HOST.get_or_init(|| WardenUnitHost {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
        });
        with_scoped_host(host, || {
            let q = QuiescenceDomain::new();
            let ts = TableSet::new(Arc::clone(&q));
            let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
            let plat = Arc::new(DummyPlatform::default());
            let mm = Arc::new(
                MmManager::new(
                    &ts,
                    Arc::new(ExtentPool::new()),
                    Arc::clone(&plat),
                    MmConfig::default(),
                )
                .unwrap(),
            );
            let reg = q.register();
            let as_h = mm.create_address_space(&reg).unwrap();
            // Spawn a live task that never enters a safepoint so entering STW would time out.
            let _init = tasks
                .spawn_init_process(&reg, rvisor_kernel_task::TaskHandleSet::default())
                .unwrap();

            let state = LiveSnapshotState {
                tasks: Arc::clone(&tasks),
                quiescence: Arc::clone(&q),
                mm: Arc::downgrade(&mm),
                kernel: Weak::new(),
                as_raw_id: 1,
                vcpus: rvisor_kernel_sys::VcpuRegistry::new(plat),
                stw: StopTheWorldCoordinator::new(),
                exited: Arc::new(AtomicBool::new(false)),
                teardown_gate: Arc::new(RwLock::new(true)),
                commit_gate: Arc::new(RwLock::new(())),
                lineage: Mutex::new(SnapshotLineage::new()),
                vdso: None,
                profile_recorder: None,
                backings: Vec::new(),
                signal_delivery_lock: Arc::default(),
                fs_guard: FsSnapshotGuard::detached_with_volumes(),
                guest_cpu: None,
                exec_env: Vec::new(),
                test_on_task_capture: None,
                test_after_vfs_capture: None,
            };

            let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
            let mut opts = CaptureOptions::durable_full(JobId::new(1, 3), HostArch::Arm64);
            opts.stw_timeout = std::time::Duration::from_millis(20);
            let err = state
                .snapshot_live(&store, opts)
                .expect_err("snapshot_live must refuse volumes before STW");
            assert!(
                matches!(
                    err,
                    WardenError::Snapshot(SnapshotError::InvalidArgument(ref m))
                        if m.contains("mounted shared volumes")
                ),
                "expected InvalidArgument for mounted shared volumes before STW, got {err:?}"
            );

            mm.destroy_address_space(&reg, as_h).unwrap();
        });
    }

    struct TestGate {
        state: Mutex<bool>,
        cv: std::sync::Condvar,
    }

    impl TestGate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(false),
                cv: std::sync::Condvar::new(),
            })
        }

        fn open(&self) {
            *self.state.lock().unwrap() = true;
            self.cv.notify_all();
        }

        fn wait(&self, timeout: std::time::Duration, label: &str) {
            let mut g = self.state.lock().unwrap();
            let deadline = std::time::Instant::now() + timeout;
            while !*g {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!rem.is_zero(), "timed out waiting on test gate `{label}`");
                let (next, _) = self.cv.wait_timeout(g, rem).unwrap();
                g = next;
            }
        }
    }

    struct GatedPhase2Store {
        inner: MemoryStore,
        block_on_kind: Option<rvisor_blob::IndexKind>,
        fail_on_kind: Option<rvisor_blob::IndexKind>,
        entered: Arc<TestGate>,
        release: Arc<TestGate>,
        manifest_puts: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl BlobStore for GatedPhase2Store {
        fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
            if id.tag.class() == BlobClass::Index
                && let Ok(env) = IndexEnvelope::decode(data)
            {
                if env.kind == rvisor_blob::IndexKind::Manifest {
                    self.manifest_puts.fetch_add(1, Ordering::Relaxed);
                }
                if self.block_on_kind == Some(env.kind) {
                    self.entered.open();
                    self.release
                        .wait(std::time::Duration::from_secs(5), "release_phase2");
                }
                if self.fail_on_kind == Some(env.kind) {
                    return Err(BlobError::Io(std::io::Error::other(
                        "injected phase2 store error",
                    )));
                }
            }
            self.inner.put(id, data)
        }

        fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
            self.inner.get(id)
        }

        fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
            self.inner.get_range(id, offset, len)
        }

        fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
            self.inner.head(id)
        }

        fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
            self.inner.delete(id, expected_version)
        }

        fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
            self.inner.list(class)
        }
    }

    fn with_parked_live_snapshot_state<F>(f: F)
    where
        F: FnOnce(&LiveSnapshotState<DummyPlatform>, &Arc<ExtentPool>),
    {
        use crate::fs_mount::{SandboxFs, WeakMmHost};

        crate::runtime::ensure_host_initialized();
        let q = QuiescenceDomain::new();
        let ts = TableSet::new(Arc::clone(&q));
        let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
        let plat = Arc::new(DummyPlatform::default());
        let pool = Arc::new(ExtentPool::new());
        let mm = Arc::new(
            MmManager::new(
                &ts,
                Arc::clone(&pool),
                Arc::clone(&plat),
                MmConfig::default(),
            )
            .unwrap(),
        );
        let reg = q.register();
        let as_h = mm.create_address_space(&reg).unwrap();
        let fs = SandboxFs::build(
            &reg,
            &tasks,
            Arc::new(WeakMmHost(Arc::downgrade(&mm))),
            Default::default(),
        )
        .unwrap();
        let init = tasks
            .spawn_init_process(
                &reg,
                rvisor_kernel_task::TaskHandleSet {
                    address_space: as_h,
                    fs_context: fs.fs_ctx(),
                    ..Default::default()
                },
            )
            .unwrap();

        let state = LiveSnapshotState {
            tasks: Arc::clone(&tasks),
            quiescence: Arc::clone(&q),
            mm: Arc::downgrade(&mm),
            kernel: Weak::new(),
            as_raw_id: 1,
            vcpus: rvisor_kernel_sys::VcpuRegistry::new(plat),
            stw: StopTheWorldCoordinator::new(),
            exited: Arc::new(AtomicBool::new(false)),
            teardown_gate: Arc::new(RwLock::new(true)),
            commit_gate: Arc::new(RwLock::new(())),
            lineage: Mutex::new(SnapshotLineage::new()),
            vdso: None,
            profile_recorder: None,
            backings: Vec::new(),
            signal_delivery_lock: Arc::default(),
            fs_guard: fs.snapshot_guard(),
            guest_cpu: None,
            exec_env: Vec::new(),
            test_on_task_capture: None,
            test_after_vfs_capture: None,
        };

        struct SetTrueOnDrop<'a>(&'a AtomicBool);
        impl Drop for SetTrueOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let done = Arc::new(AtomicBool::new(false));
        let done_bg = Arc::clone(&done);
        let tasks_bg = Arc::clone(&tasks);
        let q_bg = Arc::clone(&q);
        let mut owner = init.owner;
        std::thread::scope(|scope| {
            let _stop_runner = SetTrueOnDrop(&done);
            let runner = scope.spawn(move || {
                let mut r = q_bg.register();
                while !done_bg.load(Ordering::Acquire) {
                    let (next_owner, _) = tasks_bg.park_if_stop_requested(owner, &mut r);
                    owner = next_owner;
                    std::thread::yield_now();
                }
                owner
            });
            f(&state, &pool);
            done.store(true, Ordering::Release);
            let _owner = runner.join().unwrap();
        });

        let _ = fs.teardown(&reg);
        mm.destroy_address_space(&reg, as_h).unwrap();
        drop(state);
        drop(mm);
        assert_eq!(
            pool.live_frames(),
            0,
            "frozen holds must all be released after teardown"
        );
    }

    #[test]
    fn snapshot_live_with_after_phase1_overlaps_hook_with_blocked_phase2_store() {
        with_parked_live_snapshot_state(|state, _pool| {
            let entered = TestGate::new();
            let release = TestGate::new();
            let manifest_puts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let store: Arc<dyn BlobStore> = Arc::new(GatedPhase2Store {
                inner: MemoryStore::new(),
                block_on_kind: Some(rvisor_blob::IndexKind::Manifest),
                fail_on_kind: None,
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                manifest_puts: Arc::clone(&manifest_puts),
            });

            let mut hook_ran_while_phase2_blocked = false;
            let mut teardown_gate_unlocked_during_hook = false;
            let opts = CaptureOptions::durable_full(JobId::new(91, 1), HostArch::Arm64);
            let outcome = state.snapshot_live_with_after_phase1(
                &store,
                opts,
                &mut || {
                    // Phase 2 must already have entered `put_index(SnapshotManifest)`
                    // while we are inside `after_phase1`, proving true overlap!
                    entered.wait(std::time::Duration::from_secs(5), "phase2_entered");
                    teardown_gate_unlocked_during_hook = state.teardown_gate.try_read().is_ok();
                    hook_ran_while_phase2_blocked = true;
                    release.open();
                    Ok(())
                },
                &mut || panic!("on_hook_failure must not run when hook succeeds"),
            );

            assert!(hook_ran_while_phase2_blocked);
            assert!(
                teardown_gate_unlocked_during_hook,
                "teardown_gate must already be dropped before after_phase1 runs"
            );
            let committed = match outcome {
                LiveSnapshotWithHookOutcome::Committed(c) => c,
                other => panic!("expected Committed, got {other:?}"),
            };
            assert_eq!(manifest_puts.load(Ordering::Relaxed), 1);
            assert_eq!(state.lineage().last_manifest, Some(committed.manifest_id));
        });
    }

    #[test]
    fn snapshot_live_with_after_phase1_phase2_failure_keeps_hook_once_and_preserves_lineage() {
        with_parked_live_snapshot_state(|state, _pool| {
            let entered = TestGate::new();
            let release = TestGate::new();
            release.open();
            let manifest_puts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let store: Arc<dyn BlobStore> = Arc::new(GatedPhase2Store {
                inner: MemoryStore::new(),
                block_on_kind: None,
                fail_on_kind: Some(rvisor_blob::IndexKind::Manifest),
                entered,
                release,
                manifest_puts,
            });

            let mut hook_calls = 0usize;
            let opts = CaptureOptions::durable_full(JobId::new(91, 2), HostArch::Arm64);
            let outcome = state.snapshot_live_with_after_phase1(
                &store,
                opts,
                &mut || {
                    hook_calls += 1;
                    Ok(())
                },
                &mut || panic!("on_hook_failure must not run when hook succeeds"),
            );

            assert_eq!(hook_calls, 1, "after_phase1 must run exactly once");
            assert!(
                matches!(
                    outcome,
                    LiveSnapshotWithHookOutcome::Phase2FailedAfterHook(WardenError::Snapshot(_))
                ),
                "expected Phase2FailedAfterHook, got {outcome:?}"
            );
            assert_eq!(
                state.lineage().last_manifest,
                None,
                "failed Phase 2 must not advance snapshot lineage"
            );
        });
    }

    #[test]
    fn snapshot_live_with_after_phase1_hook_failure_cancels_phase2_before_manifest() {
        with_parked_live_snapshot_state(|state, _pool| {
            let entered = TestGate::new();
            let release = TestGate::new();
            let manifest_puts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let store: Arc<dyn BlobStore> = Arc::new(GatedPhase2Store {
                inner: MemoryStore::new(),
                // Block on TableImage (RVPT0002), which runs before SnapshotManifest.
                block_on_kind: Some(rvisor_blob::IndexKind::TableImageIndex),
                fail_on_kind: None,
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                manifest_puts: Arc::clone(&manifest_puts),
            });

            // Once `after_phase1` observes Phase 2 blocked on TableImage, it returns
            // `Err`; `capture` sets `cancelled = true` and then invokes `on_hook_failure`
            // which releases TableImage, guaranteeing the subsequent SnapshotManifest
            // write observes `cancelled == true` with zero timing races.
            let mut failure_cb_ran = false;
            let opts = CaptureOptions::durable_full(JobId::new(91, 3), HostArch::Arm64);
            let outcome = state.snapshot_live_with_after_phase1(
                &store,
                opts,
                &mut || {
                    entered.wait(std::time::Duration::from_secs(5), "table_image_entered");
                    Err("simulated GPU resume failure".into())
                },
                &mut || {
                    failure_cb_ran = true;
                    release.open();
                },
            );

            assert!(failure_cb_ran, "on_hook_failure must run on hook error");

            assert!(
                matches!(
                    outcome,
                    LiveSnapshotWithHookOutcome::HookFailed(ref m)
                        if m == "simulated GPU resume failure"
                ),
                "expected HookFailed, got {outcome:?}"
            );
            assert_eq!(
                manifest_puts.load(Ordering::Relaxed),
                0,
                "cancelled Phase 2 must not commit a SnapshotManifest"
            );
            assert_eq!(
                state.lineage().last_manifest,
                None,
                "aborted snapshot must not advance lineage"
            );
        });
    }

    #[test]
    fn snapshot_live_with_after_phase1_phase1_error_skips_hook() {
        with_parked_live_snapshot_state(|state, _pool| {
            let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
            let mut hook_calls = 0usize;
            let mut opts = CaptureOptions::durable_full(JobId::new(91, 4), HostArch::Arm64);
            opts.parts = SnapshotParts::FILESYSTEM;
            let outcome = state.snapshot_live_with_after_phase1(
                &store,
                opts,
                &mut || {
                    hook_calls += 1;
                    Ok(())
                },
                &mut || panic!("on_hook_failure must not run on Phase 1 failure"),
            );

            assert_eq!(
                hook_calls, 0,
                "Phase 1 failure must not invoke after_phase1"
            );
            assert!(
                matches!(
                    outcome,
                    LiveSnapshotWithHookOutcome::Phase1Failed(WardenError::Snapshot(
                        SnapshotError::InvalidParts(_)
                    ))
                ),
                "expected Phase1Failed(InvalidParts), got {outcome:?}"
            );
        });
    }
}
