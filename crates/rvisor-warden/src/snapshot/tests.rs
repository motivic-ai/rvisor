use core::sync::atomic::{AtomicU8, AtomicU64};
use std::collections::HashMap;
use std::sync::atomic::Ordering;

use rvisor_blob::{BlobClass, BlobError, BlobMeta, IndexEnvelope, MemoryStore};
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
use rvisor_warden_snapshot::{SnapshotError, SnapshotMode, SnapshotParts};

use crate::fs_mount::{RVFS_FS_KIND, RVPT_TABLE_NAME};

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

type QuiesceHook = Box<dyn Fn(SpaceId) -> Result<(), PlatformError> + Send + Sync>;

#[derive(Default)]
struct DummyPlatform {
    on_kick: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    on_quiesce: std::sync::OnceLock<QuiesceHook>,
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
    fn map(&self, _: SpaceId, _: GuestRange, _: MapSource, _: Prot) -> Result<(), PlatformError> {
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
    fn quiesce(&self, space: SpaceId) -> Result<(), PlatformError> {
        if let Some(cb) = self.on_quiesce.get() {
            cb(space)
        } else {
            Ok(())
        }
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

        // Bare TmpFs-only roots reject `export_image_live` and `fs_diff` cleanly before STW.
        let img_err = state
            .export_image_live(&store, false, None)
            .expect_err("export_image_live must fail closed on bare TmpFs root");
        assert!(matches!(
            img_err,
            WardenError::Snapshot(SnapshotError::InvalidParts(_))
        ));
        let diff_err = state
            .fs_diff(&crate::fs_diff::FsDiffOptions::default())
            .expect_err("fs_diff must fail closed on bare TmpFs root");
        assert!(matches!(
            diff_err,
            WardenError::Snapshot(SnapshotError::InvalidArgument(_))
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
        DevFs, DevPtsFs, FdTable, MountFlags, OpenFlags, PtyIoctl, TmpFs, TmpFsConfig, Vfs,
        VfsSnapshot, Winsize,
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
        let (quiesce, tty_handle, io_lock) = TtySnapshotQuiesce::from_parts_for_test(&master_fds);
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
                let held =
                    thread::scope(|s| s.spawn(|| kick_lock.try_lock().is_err()).join().unwrap());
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
    with_parked_live_snapshot_state_with_platform(Arc::new(DummyPlatform::default()), f);
}

fn with_parked_live_snapshot_state_with_platform<F>(plat: Arc<DummyPlatform>, f: F)
where
    F: FnOnce(&LiveSnapshotState<DummyPlatform>, &Arc<ExtentPool>),
{
    use crate::fs_mount::{SandboxFs, WeakMmHost};

    crate::runtime::ensure_host_initialized();
    let q = QuiescenceDomain::new();
    let ts = TableSet::new(Arc::clone(&q));
    let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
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

#[test]
fn cancellable_blob_store_allows_writes_and_reads_when_uncancelled() {
    let inner: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let store = super::cancel_store::CancellableBlobStore {
        inner: Arc::clone(&inner),
        cancelled,
    };

    let (data_id, data_meta) = store.put_data(b"hello-cancellable").unwrap();
    assert_eq!(data_meta.size, 17);
    assert_eq!(store.get(&data_id).unwrap(), b"hello-cancellable");
    assert_eq!(store.get_range(&data_id, 6, 11).unwrap(), b"cancellable");
    let mut dst = [0u8; 5];
    store.get_range_into(&data_id, 0, &mut dst).unwrap();
    assert_eq!(&dst, b"hello");

    let payload = b"explicit-put-blob";
    let (put_id, manifest) =
        rvisor_blob::LeafManifest::compute(BlobClass::Data, payload, 4096).unwrap();
    store.put(&put_id, payload).unwrap();
    store.store_leaf_manifest(&put_id, &manifest).unwrap();
    assert!(store.head(&put_id).unwrap().is_some());

    let env = IndexEnvelope::new(
        rvisor_blob::IndexKind::ExtentTreeNode,
        vec![data_id, put_id],
        b"idx".to_vec(),
    );
    let (idx_id, _) = store.put_index(&env).unwrap();
    assert!(store.head(&idx_id).unwrap().is_some());
    assert_eq!(inner.list(None).unwrap().len(), 3);
}

#[test]
fn cancellable_blob_store_rejects_writes_after_cancel_without_partial_blobs() {
    let inner: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let store = super::cancel_store::CancellableBlobStore {
        inner: Arc::clone(&inner),
        cancelled: Arc::clone(&cancelled),
    };

    // Pre-seed one blob before cancellation.
    let (seed_id, _) = store.put_data(b"pre-cancel-seed").unwrap();
    assert_eq!(inner.list(None).unwrap().len(), 1);

    // Trip cancellation and verify every write method fails immediately with Interrupted.
    cancelled.store(true, Ordering::Release);

    let assert_interrupted = |res: Result<(), BlobError>, op: &str| match res {
        Err(BlobError::Io(e)) => {
            assert_eq!(
                e.kind(),
                std::io::ErrorKind::Interrupted,
                "{op} should fail with Interrupted, got {e:?}"
            );
        }
        other => panic!("{op} expected Err(BlobError::Io(Interrupted)), got {other:?}"),
    };

    let (put_id, manifest) =
        rvisor_blob::LeafManifest::compute(BlobClass::Data, b"blocked-put", 4096).unwrap();
    assert_interrupted(store.put(&put_id, b"blocked-put").map(|_| ()), "put");
    assert_interrupted(store.put_data(b"blocked-data").map(|_| ()), "put_data");
    assert_interrupted(
        store.store_leaf_manifest(&put_id, &manifest),
        "store_leaf_manifest",
    );
    let env = IndexEnvelope::new(
        rvisor_blob::IndexKind::ExtentTreeNode,
        vec![seed_id],
        b"blocked-idx".to_vec(),
    );
    assert_interrupted(store.put_index(&env).map(|_| ()), "put_index");

    // Inner store must contain zero partial blobs from the cancelled writes,
    // while reads of previously committed blobs still succeed.
    let listed = inner.list(None).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0, seed_id);
    assert!(inner.head(&put_id).unwrap().is_none());
    assert_eq!(store.get(&seed_id).unwrap(), b"pre-cancel-seed");
}

#[test]
fn snapshot_live_calls_platform_quiesce_under_stw_and_aborts_cleanly_on_error() {
    let plat = Arc::new(DummyPlatform::default());
    let fail_quiesce = Arc::new(AtomicBool::new(true));
    let quiesced_spaces = Arc::new(Mutex::new(Vec::<SpaceId>::new()));

    let fail_cb = Arc::clone(&fail_quiesce);
    let spaces_cb = Arc::clone(&quiesced_spaces);
    let _ = plat.on_quiesce.set(Box::new(move |space| {
        spaces_cb.lock().unwrap().push(space);
        if fail_cb.load(Ordering::Acquire) {
            Err(PlatformError::Backend(11))
        } else {
            Ok(())
        }
    }));

    with_parked_live_snapshot_state_with_platform(plat, |state, _pool| {
        let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

        // 1. Failing quiesce aborts Phase 1 cleanly before memory capture without leaving STW stuck.
        let opts1 = CaptureOptions::durable_full(JobId::new(92, 1), HostArch::Arm64);
        let err = state
            .snapshot_live(&store, opts1)
            .expect_err("failed Platform::quiesce must abort snapshot capture");
        assert!(
            matches!(err, WardenError::Snapshot(_)),
            "expected WardenError::Snapshot from quiesce failure, got {err:?}"
        );
        assert_eq!(
            quiesced_spaces.lock().unwrap().as_slice(),
            &[SpaceId(1)],
            "quiesce must be called with the live address space's SpaceId"
        );
        assert_eq!(
            state.lineage().last_manifest,
            None,
            "failed quiesce must not advance snapshot lineage"
        );
        assert!(
            store.list(None).unwrap().is_empty(),
            "failed quiesce must not write any blobs to the store"
        );

        // 2. Subsequent snapshot succeeds once quiesce returns Ok(()), proving STW resumed cleanly.
        fail_quiesce.store(false, Ordering::Release);
        quiesced_spaces.lock().unwrap().clear();
        let opts2 = CaptureOptions::durable_full(JobId::new(92, 2), HostArch::Arm64);
        let committed = state
            .snapshot_live(&store, opts2)
            .expect("snapshot must succeed after quiesce succeeds");
        assert_eq!(
            quiesced_spaces.lock().unwrap().as_slice(),
            &[SpaceId(1)],
            "quiesce must be invoked on successful STW capture"
        );
        assert_eq!(state.lineage().last_manifest, Some(committed.manifest_id));
    });
}
