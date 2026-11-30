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
use rvisor_kernel_abi::signal::{SIGKILL, SigInfo};
use rvisor_kernel_core::Platform;
use rvisor_kernel_mm::MmManager;
use rvisor_kernel_sys::VcpuRegistry;
use rvisor_kernel_table::QuiescenceDomain;
use rvisor_kernel_task::{ClockOffsets, StopTheWorldCoordinator, TaskTables};
use rvisor_protocol::JobId;
use rvisor_warden_data::{DataSessionSnapshot, LeaseGuardian, RestoredDataSession};
use rvisor_warden_snapshot::{
    BackingStatsSnapshot, BlobProfile, BlobProfileRecorder, CaptureInput, CaptureOptions,
    CommittedSnapshot, GuestCpuFeatures, PreloadReport, SnapshotEngine, SnapshotError,
    SnapshotExtentBacking, SnapshotLineage, SnapshotManifest, SnapshotParts,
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
    new_sandbox_id: u64,
    clone_guardian: &LeaseGuardian,
) -> DataCloneHygieneOutcome {
    let detached_parent_connections = parent_data.map_or(0, WardenDataFile::detach_for_clone);
    let restored_session = snapshot.restore_clone(new_sandbox_id, clone_guardian);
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

/// Object-safe live snapshot & lazy-backing introspection seam stored inside [`crate::runtime::RunningSandbox`].
pub(crate) trait LiveSnapshotOps: Send + Sync {
    fn snapshot_live(
        &self,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
    ) -> Result<CommittedSnapshot, WardenError>;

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
    pub(crate) guest_cpu: Option<GuestCpuFeatures>,
}

impl<P: Platform + 'static> LiveSnapshotState<P> {
    fn capture(
        &self,
        store: &Arc<dyn BlobStore>,
        mut options: CaptureOptions,
        end: Option<&mut dyn FnMut(&CommittedSnapshot) -> bool>,
    ) -> Result<CommittedSnapshot, WardenError> {
        options.parts.validate()?;
        if !options.parts.contains(SnapshotParts::MEMORY) {
            return Err(WardenError::Snapshot(SnapshotError::InvalidParts(
                "live sandbox snapshots require SnapshotParts::MEMORY (FS_ONLY is unsupported)",
            )));
        }
        crate::cpu_snapshot::check_host_can_capture_snapshot()?;
        if options.guest_cpu.is_none() {
            options.guest_cpu = self.guest_cpu;
        }
        let mut lineage_guard = self.lineage.lock().unwrap_or_else(|e| e.into_inner());

        // Phase 1 (STW): acquire read gate, upgrade Weak<MmManager>, pause guest,
        // verify live task count and resolve its current AddressSpace *under STW*
        // (preventing races with concurrent exit or `execve` AS swap), write-protect
        // & freeze extents, capture live task regs/FP/restart state, resume guest
        // immediately, then drop `mm` and `gate` before hashing/uploading.
        let (frozen, _commit) = 'phase1: {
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
            check_live_tasks(self.tasks.alive_tasks().len())?;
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
            let capture_parts = options.parts;
            let res = SnapshotEngine::prepare_snapshot_stopped_with(
                &input,
                options,
                &lineage_guard,
                kick,
                || {
                    self.fs_guard.check_for_parts(capture_parts)?;
                    let alive = self.tasks.alive_tasks();
                    if let Err(err) = check_live_tasks(alive.len()) {
                        stw_err = Some(err);
                        return Err(SnapshotError::InvalidArgument(
                            "sandbox live task count changed before STW".into(),
                        ));
                    }
                    let thread = self.quiescence.register();
                    let Some(handles) = self.tasks.task_handles(&thread, alive[0]) else {
                        stw_err = Some(WardenError::SandboxExited);
                        return Err(SnapshotError::InvalidArgument(
                            "sandbox task exited before STW".into(),
                        ));
                    };
                    if !handles.address_space.is_valid() {
                        stw_err = Some(WardenError::SandboxExited);
                        return Err(SnapshotError::InvalidArgument(
                            "sandbox address space released before STW".into(),
                        ));
                    }
                    Ok(vec![(self.as_raw_id, handles.address_space)])
                },
            );
            let (mut frozen, stopped) = match res {
                Ok(pair) => pair,
                Err(err) => return Err(stw_err.unwrap_or(WardenError::Snapshot(err))),
            };
            if !caller_supplied_guestfs {
                match self.fs_guard.capture_guestfs_state(&self.tasks) {
                    Ok(guestfs_state) => frozen.set_guestfs_state(guestfs_state),
                    Err(err) => {
                        let _ = stopped.resume();
                        return Err(WardenError::Snapshot(err));
                    }
                }
            }
            let Some(end) = end else {
                let _ = stopped.resume();
                check_live_tasks(frozen.live_tasks_count())?;
                break 'phase1 (frozen, commit);
            };
            // Ending modes: the world stays stopped through the commit, and the guest is
            // killed before it resumes, so it never runs past the captured point.
            check_live_tasks(frozen.live_tasks_count())?;
            let committed = frozen.commit_to_store(store)?;
            *lineage_guard = committed.lineage.clone();
            if end(&committed) {
                let thread = self.quiescence.register();
                let tg = self.tasks.init_thread_group();
                let _ = self
                    .tasks
                    .queue_group_signal(tg, SIGKILL, SigInfo::default(), &thread);
            }
            drop(stopped);
            return Ok(committed);
        };

        // Phase 2 (world running): hash frozen extents, filter false dirt, pack blobs,
        // update persistent CoW ExtentTree, commit manifest, and release frozen holds.
        let committed = frozen.commit_to_store(store)?;
        *lineage_guard = committed.lineage.clone();
        Ok(committed)
    }
}

fn check_live_tasks(count: usize) -> Result<(), WardenError> {
    match count {
        0 => Err(WardenError::SandboxExited),
        1 => Ok(()),
        _ => Err(multi_task_unsupported()),
    }
}

impl<P: Platform + 'static> LiveSnapshotOps for LiveSnapshotState<P> {
    fn snapshot_live(
        &self,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
    ) -> Result<CommittedSnapshot, WardenError> {
        self.capture(store, options, None)
    }

    fn snapshot_and_end(
        &self,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
        end: &mut dyn FnMut(&CommittedSnapshot) -> bool,
    ) -> Result<CommittedSnapshot, WardenError> {
        self.capture(store, options, Some(end))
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
}

/// Capture freezes one address space and restore resumes one task, so a
/// sandbox with several tasks would be described wrongly (multi-process
/// snapshot is M3 work).
pub(crate) fn multi_task_unsupported() -> WardenError {
    WardenError::Snapshot(SnapshotError::InvalidArgument(
        "live snapshot of a sandbox with more than one task is not supported yet".into(),
    ))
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

    struct DummyPlatform;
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
            let plat = Arc::new(DummyPlatform);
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
                fs_guard: FsSnapshotGuard::detached(),
                guest_cpu: None,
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
            let plat = Arc::new(DummyPlatform);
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
                fs_guard: FsSnapshotGuard::detached(),
                guest_cpu: None,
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
}
