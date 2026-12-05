use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_blob::BlobStore;
use rvisor_kernel_abi::signal::{SIGKILL, SigInfo};
use rvisor_kernel_core::Platform;
use rvisor_kernel_core::kind::{AddressSpace, FileContent, FsContext};
use rvisor_kernel_fs::FdTable;
use rvisor_kernel_table::Handle;
use rvisor_kernel_task::{TaskResourceIds, ThreadGroupLifecycleSnapshot};
use rvisor_warden_snapshot::{
    BackingStatsSnapshot, BlobProfile, CaptureInput, CaptureOptions, CommittedSnapshot,
    GuestCpuFeatures, SnapshotEngine, SnapshotError, SnapshotLineage, SnapshotParts,
};

use crate::error::WardenError;
use crate::fs_mount::{
    CONSOLE_FDS_KIND, CONSOLE_FDS_MOUNT_PATH, PROC_META_KIND, PROC_META_MOUNT_PATH, RVFS_FS_KIND,
    RVFS_MOUNT_PATH, RVPT_TABLE_NAME,
};
use crate::vdso::GuestVdso;

use super::cancel_store::CancellableBlobStore;
use super::{LiveSnapshotOps, LiveSnapshotState, LiveSnapshotWithHookOutcome};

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
                    "live memory snapshots require SnapshotParts::MEMORY; use export_image_live for filesystem-only image exports",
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
                    // Verify with the platform that no guest code is still executing in
                    // any live address space before volume/image/memory capture.
                    for &(_, as_h) in &spaces {
                        mm.quiesce_address_space(as_h)?;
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

    fn fs_diff(
        &self,
        opts: &rvisor_warden_guestfs::FsDiffOptions,
    ) -> Result<rvisor_warden_guestfs::FsDiff, WardenError> {
        if self.exited.load(Ordering::Acquire) {
            return Err(WardenError::SandboxExited);
        }
        if !self.fs_guard.has_image_root() {
            return Err(WardenError::Snapshot(SnapshotError::InvalidArgument(
                "fs_diff requires an RVIM image-backed root filesystem (unsupported on bare TmpFs roots)"
                    .into(),
            )));
        }
        let busy = || {
            WardenError::Snapshot(SnapshotError::UnsupportedTaskState(
                "sandbox operation in progress; retry fs_diff after it finishes",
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
        if !*gate || self.exited.load(Ordering::Acquire) {
            return Err(WardenError::SandboxExited);
        }
        let Some(mm) = self.mm.upgrade() else {
            return Err(WardenError::SandboxExited);
        };
        if self.tasks.alive_tasks().is_empty() {
            return Err(WardenError::SandboxExited);
        }
        let stopped = self
            .stw
            .stop_the_world(
                &self.tasks,
                &self.quiescence,
                Duration::from_secs(5),
                |task| {
                    self.vcpus.kick_task(task);
                },
            )
            .map_err(|err| WardenError::Snapshot(SnapshotError::from(err)))?;
        let thread = self.quiescence.register();
        let alive = self.tasks.alive_tasks();
        if alive.is_empty() {
            let _ = stopped.resume();
            return Err(WardenError::SandboxExited);
        }
        let mut seen_as = HashSet::new();
        for &task_h in &alive {
            if let Some(handles) = self.tasks.task_handles(&thread, task_h)
                && handles.address_space.is_valid()
                && seen_as.insert(handles.address_space)
                && let Err(err) = mm.quiesce_address_space(handles.address_space)
            {
                let _ = stopped.resume();
                return Err(WardenError::Mm(err));
            }
        }
        let result = self.fs_guard.compute_fs_diff(&thread, opts);
        let _ = stopped.resume();
        result
    }

    fn export_image_live(
        &self,
        store: &Arc<dyn BlobStore>,
        stop_after: bool,
        on_committed: Option<&mut dyn FnMut(&crate::rootfs::ExportedImage) -> bool>,
    ) -> Result<crate::rootfs::ExportedImage, WardenError> {
        if self.exited.load(Ordering::Acquire) {
            return Err(WardenError::SandboxExited);
        }
        if !self.fs_guard.has_image_root() {
            return Err(WardenError::Snapshot(SnapshotError::InvalidParts(
                "filesystem-only image export requires an RVIM image-backed root filesystem",
            )));
        }
        let busy = || {
            WardenError::Snapshot(SnapshotError::UnsupportedTaskState(
                "sandbox operation in progress; retry image export after it finishes",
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
        if !*gate || self.exited.load(Ordering::Acquire) {
            return Err(WardenError::SandboxExited);
        }
        let Some(mm) = self.mm.upgrade() else {
            return Err(WardenError::SandboxExited);
        };
        if self.tasks.alive_tasks().is_empty() {
            return Err(WardenError::SandboxExited);
        }
        let stopped = self
            .stw
            .stop_the_world(
                &self.tasks,
                &self.quiescence,
                Duration::from_secs(5),
                |task| {
                    self.vcpus.kick_task(task);
                },
            )
            .map_err(|err| WardenError::Snapshot(SnapshotError::from(err)))?;
        let thread = self.quiescence.register();
        let alive = self.tasks.alive_tasks();
        if alive.is_empty() {
            let _ = stopped.resume();
            return Err(WardenError::SandboxExited);
        }
        let mut seen_as = HashSet::new();
        for &task_h in &alive {
            if let Some(handles) = self.tasks.task_handles(&thread, task_h)
                && handles.address_space.is_valid()
                && seen_as.insert(handles.address_space)
                && let Err(err) = mm.quiesce_address_space(handles.address_space)
            {
                let _ = stopped.resume();
                return Err(WardenError::Mm(err));
            }
        }
        let exported = match self.fs_guard.export_portable_image(&thread, store) {
            Ok(exported) => exported,
            Err(err) => {
                let _ = stopped.resume();
                return Err(err);
            }
        };
        if stop_after {
            let should_kill = on_committed.is_none_or(|cb| cb(&exported));
            if should_kill {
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
        } else {
            let _ = stopped.resume();
            if let Some(cb) = on_committed {
                let _ = cb(&exported);
            }
        }
        Ok(exported)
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
