#![forbid(unsafe_code)]

//! Acceptance tests for GPU snapshot/restore orchestrator (D8), GPU scrub &
//! health-check engine (D6), and critical checkpoint hazards (Demos 4, 5, 6,
//! Hazards S:D6.1–S:D6.4, S:D8.4a, gVisor #16723 & #17899).

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::GuestRange;
use rvisor_protocol::{BlobClass, JobId};
use rvisor_warden_gpu::nvidia::{
    GateState, GpuUuid, HostGpuConfig, IoctlCaller, MigSliceAssignment, MockNvidiaBroker,
    NV_ESC_CARD_INFO, NV_MAX_DEVICES, NvCardInfoEntry, NvidiaProxy,
};
use rvisor_warden_gpu::object_tree::{
    NonCheckpointableReason, RmClientHandle, RmObjectHandle, RmObjectKind,
};
use rvisor_warden_gpu::passthrough::{AtomicGuestMemory, CapabilityMask, PassthroughError};
use rvisor_warden_gpu::pinned::{AddressSpaceId, InMemoryExtentBacking, PinnedExtentTracker};
use rvisor_warden_gpu::scrub::{
    DirtyReason, FileCleanMarkStore, GpuLeaseState, GpuScrubManager, GpuSlotKey, HealthError,
    MockGpuHealthChecker, MockGpuScrubber, ScrubError, ScrubManagerError,
};
use rvisor_warden_gpu::snapshot::{
    CheckpointStorageMode, CudaDriverError, DeviceMappingFault, GpuSnapshotImage,
    GpuSnapshotOrchestrator, InMemoryCustomStorageSink, MockCudaCheckpointDriver,
    MockCudaProcessState, MockSandboxProcessControl, SandboxProcessControl, SnapshotConfig,
    SnapshotError, TaskInfo,
};

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct UniqueTempDir {
    path: PathBuf,
}

impl UniqueTempDir {
    fn new(prefix: &str) -> Self {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rvisor-{prefix}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }
}

impl Drop for UniqueTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn h100_gpu(host_minor: u32, host_gpu_id: u32, uuid_byte: u8) -> HostGpuConfig {
    HostGpuConfig {
        host_minor,
        host_gpu_id,
        pci_domain: 0,
        pci_bus: 0x40 + host_minor as u8,
        pci_slot: 0,
        pci_function: 0,
        pci_vendor_id: 0x10DE,
        pci_device_id: 0x2330,
        model_name: "NVIDIA H100 80GB HBM3".into(),
        driver_version: "580.65.06".into(),
        uuid: GpuUuid([uuid_byte; 16]),
        total_vram_bytes: 80 * 1024 * 1024 * 1024,
        mig_slice: None,
    }
}

fn seed_checkpointable_vram(proxy: &NvidiaProxy<MockNvidiaBroker>, client: u32, vram_bytes: u64) {
    proxy.with_object_tree_mut(|tree| {
        let c = RmClientHandle(client);
        let root = RmObjectHandle(client);
        tree.create_client(c).unwrap();
        let dev = RmObjectHandle(client + 1);
        tree.alloc_object(
            c,
            root,
            dev,
            RmObjectKind::Device {
                virtual_gpu_index: 0,
            },
        )
        .unwrap();
        tree.alloc_object(
            c,
            dev,
            RmObjectHandle(client + 2),
            RmObjectKind::ComputeContext,
        )
        .unwrap();
        tree.alloc_object(
            c,
            dev,
            RmObjectHandle(client + 3),
            RmObjectKind::DeviceMemory { bytes: vram_bytes },
        )
        .unwrap();
    });
}

#[test]
fn demo4_live_snapshot_resume_and_clone_with_uuid_remap_and_inherited_headroom() {
    const MIB: u64 = 1024 * 1024;
    let vram_size: u64 = 4 * MIB;
    let base_limit: u64 = 10 * MIB;
    let base_usage: u64 = 8 * MIB;
    // Notice: 8 MiB app RAM + 4 MiB VRAM checkpoint = 12 MiB > 10 MiB base limit!
    // Both source snapshot AND clone restore MUST rely on table-persisted VRAM headroom.

    let src_gpu = h100_gpu(0, 0x100, 0x11);
    let src_uuid = src_gpu.uuid;
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    seed_checkpointable_vram(&src_proxy, 0xC100, vram_size);

    // Driver-pinned guest DMA buffer with DMA-written bytes.
    let mut backing = InMemoryExtentBacking::new();
    let mut pinned = PinnedExtentTracker::new();
    let dma_range = GuestRange::new(0x1000_0000, 4096);
    let dma_ext = backing.alloc_extent(AddressSpaceId(1), dma_range, vec![0x10; 4096], false);
    let pin = pinned
        .pin_range(
            gpu0.broker_fd,
            AddressSpaceId(1),
            dma_range,
            dma_ext,
            None,
            &mut backing,
        )
        .unwrap();
    backing
        .simulate_dma_write(pin.extent, 0, b"DMA-TENSOR-LIVE!")
        .unwrap();

    // Two processes: CUDA process (tgid 100, leader 100 + worker 101 + restore thread 102)
    // and non-CUDA sidecar process (tgid 200).
    let mut src_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    src_ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    src_ctrl.add_task(TaskInfo {
        tid: 101,
        tgid: 100,
        is_leader: false,
        open_device_fds: vec![],
    });
    src_ctrl.add_task(TaskInfo {
        tid: 200,
        tgid: 200,
        is_leader: true,
        open_device_fds: vec![],
    });

    // Build deterministic 4 MiB model weight buffer to verify bit-for-bit survival across clone.
    let mut model_weights = vec![0u8; vram_size as usize];
    for (i, b) in model_weights.iter_mut().enumerate() {
        *b = ((i * 31 + 7) & 0xFF) as u8;
    }

    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(100, src_uuid, model_weights.clone(), Some(102));
    // Simulate non-restore worker thread 101 faulting on a released GPU mapping during checkpoint!
    src_driver.inject_fault_during_checkpoint = Some(DeviceMappingFault {
        tgid: 100,
        tid: 101,
        fault_addr: 0x7F00_4000,
    });

    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
    let (image, src_resume_report) = orch
        .live_snapshot_and_resume(
            &src_proxy,
            &pinned,
            &backing,
            &mut src_ctrl,
            &mut src_driver,
            None,
        )
        .unwrap();

    // Verify source paused non-CUDA process (200) during checkpoint, NOT CUDA process (100).
    assert_eq!(src_ctrl.pause_history, vec![200]);
    assert_eq!(src_ctrl.stw_count, 1);
    assert_eq!(src_ctrl.resume_all_count, 1);

    // Verify snapshot image captured headroom, parked task, DMA pinned bytes, and hardware spec.
    assert_eq!(image.state.headroom_bytes, vram_size);
    assert_eq!(image.state.tracked_vram_bytes, vram_size);
    assert_eq!(image.state.guest_ram_checkpoint_bytes, vram_size);
    assert_eq!(image.state.parked_tasks, vec![101]);
    assert_eq!(image.pinned_extents.len(), 1);
    assert_eq!(&image.pinned_extents[0].bytes[..16], b"DMA-TENSOR-LIVE!");

    // Verify source sandbox is back to 100% healthy running state with zero leaked headroom!
    assert_eq!(src_resume_report.dropped_headroom_bytes, vram_size);
    assert_eq!(src_resume_report.unparked_tasks, vec![101]);
    assert_eq!(src_ctrl.memory_headroom_bytes(), 0);
    assert_eq!(src_ctrl.memory_usage_bytes(), base_usage);
    assert!(src_ctrl.parked_tasks().is_empty());
    assert!(!src_ctrl.is_world_stopped());
    assert_eq!(src_proxy.gate().state(), GateState::Open);
    assert_eq!(
        src_driver.process_state(100),
        Some(MockCudaProcessState::Running)
    );

    // Serialize & deserialize the snapshot image cleanly.
    let encoded = image.to_bytes();
    let decoded = GpuSnapshotImage::from_bytes(&encoded).unwrap();
    assert_eq!(decoded, image);

    // Clone onto a DIFFERENT physical H100 GPU (different host minor & different UUID!).
    let target_gpu = h100_gpu(3, 0x400, 0x99);
    let target_uuid = target_gpu.uuid;
    assert_ne!(target_uuid, src_uuid);

    let target_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![target_gpu.clone()]),
        vec![target_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    // Clone starts with the same tight 10 MiB base limit / 8 MiB base usage —
    // would OOM without inheriting `headroom_bytes` from `GpuSnapshotState`!
    let mut target_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    let mut target_driver = MockCudaCheckpointDriver::new(true);

    let clone_report = orch
        .restore_from_snapshot(
            &decoded,
            &target_proxy,
            &mut target_ctrl,
            &mut target_driver,
            None,
        )
        .unwrap();

    // Verify UUID remapping, inherited & dropped headroom, unparked worker, open gate, and intact weights!
    assert_eq!(clone_report.remapping.map_uuid(src_uuid), Some(target_uuid));
    assert_eq!(clone_report.inherited_headroom_bytes, vram_size);
    assert_eq!(clone_report.dropped_headroom_bytes, vram_size);
    assert_eq!(clone_report.unparked_tasks, vec![101]);
    assert_eq!(clone_report.restored_tgids, vec![100]);
    assert_eq!(target_ctrl.memory_headroom_bytes(), 0);
    assert_eq!(target_ctrl.memory_usage_bytes(), base_usage);
    assert!(target_ctrl.parked_tasks().is_empty());
    assert_eq!(target_proxy.gate().state(), GateState::Open);
    assert_eq!(target_proxy.total_device_vram_bytes(), vram_size);
    assert_eq!(
        target_driver.process_state(100),
        Some(MockCudaProcessState::Running)
    );
    assert_eq!(target_driver.process_gpu_uuid(100), Some(target_uuid));
    assert_eq!(
        target_driver.process_vram(100),
        Some(model_weights.as_slice())
    );
}

#[test]
fn restore_enforces_exact_card_model_pci_id_and_driver_version_match() {
    let src_gpu = h100_gpu(0, 0x100, 0x11);
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu.clone()],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    seed_checkpointable_vram(&src_proxy, 0x10, 4096);

    let mut ctrl = MockSandboxProcessControl::new(1024 * 1024, 0);
    ctrl.add_task(TaskInfo {
        tid: 1,
        tgid: 1,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd],
    });
    let mut driver = MockCudaCheckpointDriver::new(true);
    driver.register_process(1, src_gpu.uuid, vec![0x55; 4096], Some(2));

    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
    let (image, _) = orch
        .live_snapshot_and_resume(
            &src_proxy,
            &PinnedExtentTracker::new(),
            &InMemoryExtentBacking::new(),
            &mut ctrl,
            &mut driver,
            None,
        )
        .unwrap();

    // 1. Different model name -> rejected.
    let mut wrong_model = h100_gpu(0, 0x100, 0x22);
    wrong_model.model_name = "NVIDIA A100 80GB SXM4".into();
    let p1 = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![wrong_model.clone()]),
        vec![wrong_model],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    assert!(matches!(
        orch.restore_from_snapshot(
            &image,
            &p1,
            &mut MockSandboxProcessControl::new(1024 * 1024, 0),
            &mut MockCudaCheckpointDriver::new(true),
            None,
        ),
        Err(SnapshotError::HardwareMismatch { .. })
    ));

    // 2. Different PCI device ID -> rejected.
    let mut wrong_pci = h100_gpu(0, 0x100, 0x33);
    wrong_pci.pci_device_id = 0x2331;
    let p2 = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![wrong_pci.clone()]),
        vec![wrong_pci],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    assert!(matches!(
        orch.restore_from_snapshot(
            &image,
            &p2,
            &mut MockSandboxProcessControl::new(1024 * 1024, 0),
            &mut MockCudaCheckpointDriver::new(true),
            None,
        ),
        Err(SnapshotError::HardwareMismatch { .. })
    ));

    // 3. Different driver version -> rejected.
    let mut wrong_driver = h100_gpu(0, 0x100, 0x44);
    wrong_driver.driver_version = "580.99.01".into();
    let p3 = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![wrong_driver.clone()]),
        vec![wrong_driver],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    assert!(matches!(
        orch.restore_from_snapshot(
            &image,
            &p3,
            &mut MockSandboxProcessControl::new(1024 * 1024, 0),
            &mut MockCudaCheckpointDriver::new(true),
            None,
        ),
        Err(SnapshotError::HardwareMismatch { .. })
    ));
}

#[test]
fn demo5_pre_checkpoint_refusal_for_uvm_mig_graphics_and_non_savable_fd_leaves_sandbox_healthy() {
    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());

    // Helper verifying that every refusal executes BEFORE any checkpoint() call
    // and leaves the sandbox unlocked, gate open, and 100% healthy.
    let assert_refused_cleanly = |proxy: &NvidiaProxy<MockNvidiaBroker>,
                                  ctrl: &mut MockSandboxProcessControl,
                                  driver: &mut MockCudaCheckpointDriver|
     -> Vec<NonCheckpointableReason> {
        let err = orch
            .take_snapshot(
                proxy,
                &PinnedExtentTracker::new(),
                &InMemoryExtentBacking::new(),
                ctrl,
                driver,
                None,
            )
            .unwrap_err();
        let SnapshotError::NotCheckpointable(reasons) = err else {
            panic!("expected NotCheckpointable, got {err:?}");
        };
        assert_eq!(
            driver.checkpoint_call_count, 0,
            "MUST refuse BEFORE any checkpoint() call!"
        );
        assert_eq!(driver.lock_call_count, 1);
        assert_eq!(driver.unlock_call_count, 1);
        assert_eq!(
            driver.process_state(100),
            Some(MockCudaProcessState::Running)
        );
        assert_eq!(proxy.gate().state(), GateState::Open);
        assert_eq!(ctrl.memory_headroom_bytes(), 0);
        assert!(!ctrl.is_world_stopped());
        reasons
    };

    // Case A: Unified Memory (UVM) allocation.
    {
        let gpu = h100_gpu(0, 0x100, 0x01);
        let proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![gpu.clone()]),
            vec![gpu.clone()],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let ctl = proxy.open_ctl(0).unwrap();
        seed_checkpointable_vram(&proxy, 0x10, 4096);
        proxy.with_object_tree_mut(|t| {
            t.alloc_object(
                RmClientHandle(0x10),
                RmObjectHandle(0x10),
                RmObjectHandle(0x99),
                RmObjectKind::UvmAllocation { bytes: 8192 },
            )
            .unwrap();
        });
        let mut ctrl = MockSandboxProcessControl::new(1024 * 1024, 0);
        ctrl.add_task(TaskInfo {
            tid: 100,
            tgid: 100,
            is_leader: true,
            open_device_fds: vec![ctl.guest_fd],
        });
        let mut driver = MockCudaCheckpointDriver::new(true);
        driver.register_process(100, gpu.uuid, vec![1; 4096], None);

        let reasons = assert_refused_cleanly(&proxy, &mut ctrl, &mut driver);
        assert!(reasons.iter().any(|r| matches!(
            r,
            NonCheckpointableReason::UvmAllocation { bytes: 8192, .. }
        )));
    }

    // Case B: MIG slice assignment.
    {
        let mut gpu = h100_gpu(0, 0x100, 0x02);
        gpu.mig_slice = Some(MigSliceAssignment {
            gi_id: 1,
            ci_id: 0,
            gi_cap_minor: 1,
            ci_cap_minor: 2,
            slice_profile: "1g.10gb".into(),
            mig_uuid: GpuUuid([0xBB; 16]),
            memory_bytes: 10 * 1024 * 1024 * 1024,
        });
        let proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![gpu.clone()]),
            vec![gpu.clone()],
            CapabilityMask::DEFAULT_COMPUTE.union(CapabilityMask::MIG),
        );
        let ctl = proxy.open_ctl(0).unwrap();
        let mut ctrl = MockSandboxProcessControl::new(1024 * 1024, 0);
        ctrl.add_task(TaskInfo {
            tid: 100,
            tgid: 100,
            is_leader: true,
            open_device_fds: vec![ctl.guest_fd],
        });
        let mut driver = MockCudaCheckpointDriver::new(true);
        driver.register_process(100, GpuUuid([0xBB; 16]), vec![1; 4096], None);

        let reasons = assert_refused_cleanly(&proxy, &mut ctrl, &mut driver);
        assert!(reasons.iter().any(|r| matches!(
            r,
            NonCheckpointableReason::MigSliceAssigned {
                gi_id: 1,
                ci_id: 0,
                ..
            }
        )));
    }

    // Case C: Graphics + Video contexts + non-savable device FD.
    {
        let gpu = h100_gpu(0, 0x100, 0x03);
        let caps = CapabilityMask::DEFAULT_COMPUTE
            .union(CapabilityMask::GRAPHICS)
            .union(CapabilityMask::VIDEO);
        let proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![gpu.clone()]),
            vec![gpu.clone()],
            caps,
        );
        let ctl = proxy.open_ctl(0).unwrap();
        let non_savable_fd = proxy
            .open_non_savable_device("/dev/nvidia-modeset", 77, 0)
            .unwrap();
        seed_checkpointable_vram(&proxy, 0x10, 4096);
        proxy.with_object_tree_mut(|t| {
            t.alloc_object(
                RmClientHandle(0x10),
                RmObjectHandle(0x10),
                RmObjectHandle(0x50),
                RmObjectKind::GraphicsContext,
            )
            .unwrap();
            t.alloc_object(
                RmClientHandle(0x10),
                RmObjectHandle(0x10),
                RmObjectHandle(0x51),
                RmObjectKind::VideoContext,
            )
            .unwrap();
        });
        let mut ctrl = MockSandboxProcessControl::new(1024 * 1024, 0);
        ctrl.add_task(TaskInfo {
            tid: 100,
            tgid: 100,
            is_leader: true,
            open_device_fds: vec![ctl.guest_fd, non_savable_fd.guest_fd],
        });
        let mut driver = MockCudaCheckpointDriver::new(true);
        driver.register_process(100, gpu.uuid, vec![1; 4096], None);

        let reasons = assert_refused_cleanly(&proxy, &mut ctrl, &mut driver);
        assert!(
            reasons
                .iter()
                .any(|r| matches!(r, NonCheckpointableReason::GraphicsContext { .. }))
        );
        assert!(
            reasons
                .iter()
                .any(|r| matches!(r, NonCheckpointableReason::VideoContext { .. }))
        );
        assert!(reasons.iter().any(|r| matches!(
            r,
            NonCheckpointableReason::NonSavableDeviceFd { guest_fd }
                if *guest_fd == non_savable_fd.guest_fd
        )));
    }
}

#[test]
fn lock_timeout_unlocks_prior_processes_and_never_leaves_gate_armed() {
    let gpu = h100_gpu(0, 0x100, 0x05);
    let proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![gpu.clone()]),
        vec![gpu.clone()],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let fd1 = proxy.open_ctl(0).unwrap();
    let fd2 = proxy.open_ctl(0).unwrap();

    let mut ctrl = MockSandboxProcessControl::new(1024 * 1024, 0);
    ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![fd1.guest_fd],
    });
    ctrl.add_task(TaskInfo {
        tid: 200,
        tgid: 200,
        is_leader: true,
        open_device_fds: vec![fd2.guest_fd],
    });

    let mut driver = MockCudaCheckpointDriver::new(true);
    driver.register_process(100, gpu.uuid, vec![1; 4096], None);
    driver.register_process(200, gpu.uuid, vec![2; 4096], None);
    driver.fail_lock_timeout_tgid = Some(200);

    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
    let err = orch
        .take_snapshot(
            &proxy,
            &PinnedExtentTracker::new(),
            &InMemoryExtentBacking::new(),
            &mut ctrl,
            &mut driver,
            None,
        )
        .unwrap_err();

    assert_eq!(
        err,
        SnapshotError::LockFailed(CudaDriverError::LockTimeout { tgid: 200 })
    );
    // Process 100 was locked then cleanly rolled back; gate was NEVER armed!
    assert_eq!(driver.unlock_call_count, 1);
    assert_eq!(driver.checkpoint_call_count, 0);
    assert_eq!(
        driver.process_state(100),
        Some(MockCudaProcessState::Running)
    );
    assert_eq!(
        driver.process_state(200),
        Some(MockCudaProcessState::Running)
    );
    assert_eq!(proxy.gate().state(), GateState::Open);
}

#[test]
fn gvisor_16723_discovers_non_leader_thread_cuda_fds_and_checkpoints_sequentially() {
    let gpu = h100_gpu(0, 0x100, 0x06);
    let proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![gpu.clone()]),
        vec![gpu.clone()],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let worker_fd = proxy.open_gpu(0, 0).unwrap();
    let leader_fd = proxy.open_gpu(0, 0).unwrap();
    seed_checkpointable_vram(&proxy, 0x10, 8192);

    let mut ctrl = MockSandboxProcessControl::new(1024 * 1024, 0);
    // Process 500: thread-group leader (tid 500) has ZERO GPU FDs, while non-leader
    // worker thread (tid 501) holds the open GPU FD (e.g. unshared FD table).
    ctrl.add_task(TaskInfo {
        tid: 500,
        tgid: 500,
        is_leader: true,
        open_device_fds: vec![],
    });
    ctrl.add_task(TaskInfo {
        tid: 501,
        tgid: 500,
        is_leader: false,
        open_device_fds: vec![worker_fd.guest_fd],
    });
    // Process 600: standard leader holding GPU FD.
    ctrl.add_task(TaskInfo {
        tid: 600,
        tgid: 600,
        is_leader: true,
        open_device_fds: vec![leader_fd.guest_fd],
    });
    // Process 700: non-CUDA process.
    ctrl.add_task(TaskInfo {
        tid: 700,
        tgid: 700,
        is_leader: true,
        open_device_fds: vec![],
    });

    let discovered = GpuSnapshotOrchestrator::discover_cuda_processes(&proxy, &ctrl);
    assert_eq!(discovered.into_iter().collect::<Vec<_>>(), vec![500, 600]);

    let mut driver = MockCudaCheckpointDriver::new(true);
    driver.register_process(500, gpu.uuid, vec![0xAA; 4096], Some(509));
    driver.register_process(600, gpu.uuid, vec![0xBB; 4096], Some(609));

    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
    let (image, _) = orch
        .live_snapshot_and_resume(
            &proxy,
            &PinnedExtentTracker::new(),
            &InMemoryExtentBacking::new(),
            &mut ctrl,
            &mut driver,
            None,
        )
        .unwrap();

    // Non-CUDA process 700 paused; BOTH 500 and 600 discovered & checkpointed sequentially.
    assert_eq!(ctrl.pause_history, vec![700]);
    assert_eq!(driver.checkpoint_sequence, vec![500, 600]);
    assert_eq!(image.cuda_processes.len(), 2);
}

#[test]
fn gvisor_17899_restore_thread_sigsegvlock_watchdog_aborts_checkpoint_and_restore() {
    let gpu = h100_gpu(0, 0x100, 0x07);
    let proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![gpu.clone()]),
        vec![gpu.clone()],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = proxy.open_ctl(0).unwrap();
    seed_checkpointable_vram(&proxy, 0x10, 4096);

    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());

    // Part A: Restore thread (tid 1099) faults during CHECKPOINT -> immediate abort!
    {
        let mut ctrl = MockSandboxProcessControl::new(1024 * 1024, 0);
        ctrl.add_task(TaskInfo {
            tid: 1000,
            tgid: 1000,
            is_leader: true,
            open_device_fds: vec![ctl.guest_fd],
        });
        ctrl.add_task(TaskInfo {
            tid: 2000,
            tgid: 2000,
            is_leader: true,
            open_device_fds: vec![],
        });
        let mut driver = MockCudaCheckpointDriver::new(true);
        driver.register_process(1000, gpu.uuid, vec![0xCC; 4096], Some(1099));
        driver.inject_fault_during_checkpoint = Some(DeviceMappingFault {
            tgid: 1000,
            tid: 1099,
            fault_addr: 0x7F00_DEAD,
        });

        let err = orch
            .take_snapshot(
                &proxy,
                &PinnedExtentTracker::new(),
                &InMemoryExtentBacking::new(),
                &mut ctrl,
                &mut driver,
                None,
            )
            .unwrap_err();
        assert_eq!(
            err,
            SnapshotError::RestoreThreadFaulted {
                tgid: 1000,
                tid: 1099,
                fault_addr: 0x7F00_DEAD,
            }
        );
        // Rollback left everything clean: gate open, headroom 0, non-CUDA process 2000 resumed.
        assert_eq!(proxy.gate().state(), GateState::Open);
        assert_eq!(ctrl.memory_headroom_bytes(), 0);
        assert!(!ctrl.is_process_paused(2000));
    }

    // Part B: Restore thread (tid 1099) faults during RESTORE -> immediate abort!
    {
        let mut ctrl = MockSandboxProcessControl::new(1024 * 1024, 0);
        ctrl.add_task(TaskInfo {
            tid: 1000,
            tgid: 1000,
            is_leader: true,
            open_device_fds: vec![ctl.guest_fd],
        });
        let mut driver = MockCudaCheckpointDriver::new(true);
        driver.register_process(1000, gpu.uuid, vec![0xDD; 4096], Some(1099));
        let (image, _) = orch
            .live_snapshot_and_resume(
                &proxy,
                &PinnedExtentTracker::new(),
                &InMemoryExtentBacking::new(),
                &mut ctrl,
                &mut driver,
                None,
            )
            .unwrap();

        let target_gpu = h100_gpu(1, 0x200, 0x88);
        let target_proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![target_gpu.clone()]),
            vec![target_gpu],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let mut target_ctrl = MockSandboxProcessControl::new(1024 * 1024, 0);
        let mut target_driver = MockCudaCheckpointDriver::new(true);
        target_driver.inject_fault_during_restore = Some(DeviceMappingFault {
            tgid: 1000,
            tid: 1099,
            fault_addr: 0x7F00_BEEF,
        });

        let err = orch
            .restore_from_snapshot(
                &image,
                &target_proxy,
                &mut target_ctrl,
                &mut target_driver,
                None,
            )
            .unwrap_err();
        assert_eq!(
            err,
            SnapshotError::RestoreThreadFaulted {
                tgid: 1000,
                tid: 1099,
                fault_addr: 0x7F00_BEEF,
            }
        );
        assert_eq!(target_proxy.gate().state(), GateState::Open);
        assert_eq!(target_ctrl.memory_headroom_bytes(), 0);
        assert_eq!(target_ctrl.memory_usage_bytes(), 0);
    }
}

#[test]
fn custom_storage_sink_zero_guest_ram_and_bounded_spill_window_modes() {
    const MIB: u64 = 1024 * 1024;

    // Part A: CustomStorageSink mode (R615+ / CUDA 13.4+) streams GPU VRAM directly
    // into content-addressed extents with ZERO guest RAM overhead.
    {
        let src_gpu = h100_gpu(0, 0x100, 0x12);
        let src_proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![src_gpu.clone()]),
            vec![src_gpu.clone()],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let ctl = src_proxy.open_ctl(0).unwrap();
        let vram_bytes = 2 * MIB;
        seed_checkpointable_vram(&src_proxy, 0x20, vram_bytes);

        // Tight guest RAM: 4 MiB limit with 3.9 MiB already in use (cannot fit 2 MiB VRAM!).
        let base_usage = 4 * MIB - 64 * 1024;
        let mut src_ctrl = MockSandboxProcessControl::new(4 * MIB, base_usage);
        src_ctrl.add_task(TaskInfo {
            tid: 10,
            tgid: 10,
            is_leader: true,
            open_device_fds: vec![ctl.guest_fd],
        });

        let payload: Vec<u8> = (0..vram_bytes as usize)
            .map(|i| ((i * 17 + 3) & 0xFF) as u8)
            .collect();
        let mut src_driver = MockCudaCheckpointDriver::new(false);
        src_driver.register_process(10, src_gpu.uuid, payload.clone(), Some(11));

        let mut sink = InMemoryCustomStorageSink::new(64 * MIB);
        let orch = GpuSnapshotOrchestrator::new(SnapshotConfig {
            storage_mode: CheckpointStorageMode::CustomStorage,
            ..Default::default()
        });

        let (image, _) = orch
            .live_snapshot_and_resume(
                &src_proxy,
                &PinnedExtentTracker::new(),
                &InMemoryExtentBacking::new(),
                &mut src_ctrl,
                &mut src_driver,
                Some(&mut sink),
            )
            .unwrap();

        // Zero guest RAM headroom or allocation; first-class Data BlobId reference recorded for GC!
        assert_eq!(
            image.state.storage_mode,
            CheckpointStorageMode::CustomStorage
        );
        assert_eq!(image.state.headroom_bytes, 0);
        assert_eq!(image.state.guest_ram_checkpoint_bytes, 0);
        assert_eq!(src_ctrl.memory_usage_bytes(), base_usage);
        assert_eq!(image.custom_storage_extents.len(), 1);
        assert_eq!(
            image.custom_storage_extents[0].blob_id.tag.class(),
            BlobClass::Data
        );
        assert_eq!(sink.stored_blob_count(), 1);
        assert_eq!(sink.total_stored_bytes(), vram_bytes);

        // Serialize -> deserialize -> clone onto another GPU via CustomStorageSink!
        let roundtripped = GpuSnapshotImage::from_bytes(&image.to_bytes()).unwrap();
        let target_gpu = h100_gpu(2, 0x300, 0x34);
        let target_proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![target_gpu.clone()]),
            vec![target_gpu.clone()],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let mut target_ctrl = MockSandboxProcessControl::new(4 * MIB, base_usage);
        let mut target_driver = MockCudaCheckpointDriver::new(false);

        orch.restore_from_snapshot(
            &roundtripped,
            &target_proxy,
            &mut target_ctrl,
            &mut target_driver,
            Some(&sink),
        )
        .unwrap();

        assert_eq!(target_ctrl.memory_usage_bytes(), base_usage);
        assert_eq!(target_driver.process_gpu_uuid(10), Some(target_gpu.uuid));
        assert_eq!(target_driver.process_vram(10), Some(payload.as_slice()));
    }

    // Part B: GuestRam mode with bounded spill-to-disk window (models small-RAM GPU hosts
    // where VRAM exceeds host RAM, e.g. 24 GiB VRAM / 16 GiB RAM, scaled to MiB).
    {
        let src_gpu = h100_gpu(0, 0x100, 0x56);
        let src_proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![src_gpu.clone()]),
            vec![src_gpu.clone()],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let fd1 = src_proxy.open_ctl(0).unwrap();
        let fd2 = src_proxy.open_ctl(0).unwrap();
        // Two CUDA processes holding 3 MiB each = 6 MiB total VRAM, spill window = 1 MiB.
        seed_checkpointable_vram(&src_proxy, 0x30, 3 * MIB);
        seed_checkpointable_vram(&src_proxy, 0x40, 3 * MIB);

        let mut ctrl = MockSandboxProcessControl::new(4 * MIB, 3 * MIB);
        ctrl.set_spill_window(Some(MIB));
        ctrl.add_task(TaskInfo {
            tid: 1,
            tgid: 1,
            is_leader: true,
            open_device_fds: vec![fd1.guest_fd],
        });
        ctrl.add_task(TaskInfo {
            tid: 2,
            tgid: 2,
            is_leader: true,
            open_device_fds: vec![fd2.guest_fd],
        });

        let mut driver = MockCudaCheckpointDriver::new(true);
        driver.register_process(1, src_gpu.uuid, vec![0x11; (3 * MIB) as usize], None);
        driver.register_process(2, src_gpu.uuid, vec![0x22; (3 * MIB) as usize], None);

        let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
        let image = orch
            .take_snapshot(
                &src_proxy,
                &PinnedExtentTracker::new(),
                &InMemoryExtentBacking::new(),
                &mut ctrl,
                &mut driver,
                None,
            )
            .unwrap();

        // Resident checkpoint RAM was capped at the 1 MiB spill window; 5 MiB spilled!
        assert_eq!(image.state.headroom_bytes, MIB);
        assert_eq!(image.state.spilled_bytes, 5 * MIB);
        assert_eq!(ctrl.memory_usage_bytes(), 4 * MIB);

        // Resume drops both resident checkpoint RAM and spilled bytes back to clean baseline.
        orch.resume_source(&image, &src_proxy, &mut ctrl, &mut driver, None)
            .unwrap();
        assert_eq!(ctrl.memory_usage_bytes(), 3 * MIB);
        assert_eq!(ctrl.spilled_bytes(), 0);
        assert_eq!(ctrl.memory_headroom_bytes(), 0);
    }
}

#[test]
fn lease_deadline_fence_cancels_wait_on_blocking_ioctl_immediately() {
    let gpu = h100_gpu(0, 0x100, 0x77);
    let broker = MockNvidiaBroker::new(vec![gpu.clone()]);
    // Simulate a blocking host driver ioctl lasting 500ms.
    broker.set_ioctl_delay(Some(Duration::from_millis(500)));

    let proxy = Arc::new(NvidiaProxy::new(
        broker,
        vec![gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    ));
    let ctl = proxy.open_ctl(0).unwrap();
    let mem = Arc::new(AtomicGuestMemory::new(0x80_0000, 4096));

    // Launch a blocking ioctl in the background so `in_flight_count() == 1`.
    let p_bg = Arc::clone(&proxy);
    let m_bg = Arc::clone(&mem);
    let ioctl_thread = thread::spawn(move || {
        let _ = p_bg.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_CARD_INFO,
            0x80_0000,
            NV_MAX_DEVICES * NvCardInfoEntry::WIRE_LEN,
            m_bg.as_ref(),
        );
    });

    // Wait until the blocking ioctl is definitely in flight inside the broker.
    let spin_start = Instant::now();
    while proxy.passthrough().in_flight_tracker().in_flight_count() == 0 {
        assert!(
            spin_start.elapsed() < Duration::from_secs(2),
            "blocking ioctl did not enter in-flight state"
        );
        thread::yield_now();
    }

    // Start a quiesced freeze drain (with a long 10s timeout) in another thread.
    let p_drain = Arc::clone(&proxy);
    let drain_thread = thread::spawn(move || {
        let t0 = Instant::now();
        let res = p_drain
            .passthrough()
            .in_flight_tracker()
            .wait_quiesced_drain(Duration::from_secs(10));
        (res, t0.elapsed())
    });

    // Let drain waiter enter Condvar wait, then fire urgent lease-deadline fence!
    thread::sleep(Duration::from_millis(20));
    proxy.trigger_lease_fence();

    let (drain_res, elapsed) = drain_thread.join().unwrap();
    assert_eq!(drain_res, Err(PassthroughError::Fenced));
    assert!(
        elapsed < Duration::from_millis(250),
        "lease fence MUST wake waiter immediately without waiting for 500ms blocking ioctl (took {elapsed:?})"
    );

    // Subsequent snapshot & ioctl calls fail immediately with Fenced.
    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
    assert_eq!(
        orch.take_snapshot(
            &proxy,
            &PinnedExtentTracker::new(),
            &InMemoryExtentBacking::new(),
            &mut MockSandboxProcessControl::new(1024 * 1024, 0),
            &mut MockCudaCheckpointDriver::new(true),
            None,
        ),
        Err(SnapshotError::Fenced)
    );
    assert_eq!(
        proxy.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_CARD_INFO,
            0x80_0000,
            NV_MAX_DEVICES * NvCardInfoEntry::WIRE_LEN,
            mem.as_ref(),
        ),
        Err(PassthroughError::Fenced)
    );

    // Cleanly reap background ioctl thread so no threads leak.
    ioctl_thread.join().unwrap();
}

#[test]
fn demo6_gpu_scrub_state_machine_persisted_clean_marks_restart_and_quarantine() {
    let tmp = UniqueTempDir::new("gpu-scrub-demo6");
    let boot_1 = "host-boot-uuid-0001";
    let boot_2 = "host-boot-uuid-0002";

    let whole_gpu = GpuSlotKey::whole_gpu(0, GpuUuid([0xAA; 16]));
    let mig_a = GpuSlotKey::mig_slice(1, GpuUuid([0xB1; 16]), 1, 0);
    let mig_b = GpuSlotKey::mig_slice(1, GpuUuid([0xB2; 16]), 2, 0);
    let inventory = [whole_gpu, mig_a, mig_b];

    // 1. Fresh worker startup without clean marks: ALL slots start Dirty and refuse assignment.
    let store = FileCleanMarkStore::new(&tmp.path).unwrap();
    let mut mgr = GpuScrubManager::new(inventory, boot_1, store);
    for slot in &inventory {
        assert_eq!(
            mgr.state(slot),
            Some(&GpuLeaseState::Dirty {
                reason: DirtyReason::ColdStartNoCleanMark
            })
        );
        assert!(matches!(
            mgr.assign(slot, JobId::new(1, 1)),
            Err(ScrubManagerError::NotAssignable { .. })
        ));
    }

    // 2. Scrubbing and HealthChecking intermediate states also refuse assignment.
    mgr.begin_scrub(&whole_gpu).unwrap();
    assert_eq!(mgr.state(&whole_gpu), Some(&GpuLeaseState::Scrubbing));
    assert!(matches!(
        mgr.assign(&whole_gpu, JobId::new(1, 1)),
        Err(ScrubManagerError::NotAssignable { .. })
    ));

    let after_scrub = mgr
        .finish_scrub(&whole_gpu, Ok(Default::default()))
        .unwrap();
    assert_eq!(after_scrub, GpuLeaseState::HealthChecking);
    assert!(matches!(
        mgr.assign(&whole_gpu, JobId::new(1, 1)),
        Err(ScrubManagerError::NotAssignable { .. })
    ));

    let after_hc = mgr
        .finish_health_check(&whole_gpu, Ok(Default::default()))
        .unwrap();
    assert!(after_hc.is_clean());

    let mut scrubber = MockGpuScrubber::new();
    let mut checker = MockGpuHealthChecker::new();
    mgr.scrub_and_health_check(&mig_a, &mut scrubber, &mut checker)
        .unwrap();
    mgr.scrub_and_health_check(&mig_b, &mut scrubber, &mut checker)
        .unwrap();
    assert_eq!(mgr.assignable_slots().len(), 3);

    // 3. Worker restart on the SAME host boot preserves Clean marks for unassigned GPUs!
    let store = mgr.into_store();
    let mut mgr = GpuScrubManager::new(inventory, boot_1, store);
    assert_eq!(mgr.assignable_slots().len(), 3);

    // 4. Assign whole_gpu to Job 10 -> persisted clean mark is removed BEFORE assignment!
    //    Simulate sudden worker crash mid-computation (no release call): on restart,
    //    whole_gpu MUST start Dirty while untouched mig_a & mig_b remain Clean!
    let job_10 = JobId::new(1, 10);
    mgr.assign(&whole_gpu, job_10).unwrap();
    let store = mgr.into_store();
    let mut mgr = GpuScrubManager::new(inventory, boot_1, store);
    assert!(mgr.state(&whole_gpu).unwrap().is_dirty());
    assert!(mgr.state(&mig_a).unwrap().is_clean());
    assert!(mgr.state(&mig_b).unwrap().is_clean());
    assert!(matches!(
        mgr.assign(&whole_gpu, JobId::new(1, 11)),
        Err(ScrubManagerError::NotAssignable { .. })
    ));

    // 5. Demo 6: kill workload mid-computation -> Dirty -> failed health check quarantines
    //    the card as Faulted so the next tenant cannot be poisoned!
    let job_11 = JobId::new(1, 11);
    mgr.assign(&mig_a, job_11).unwrap();
    mgr.release_on_kill(&mig_a, job_11).unwrap();
    assert_eq!(
        mgr.state(&mig_a),
        Some(&GpuLeaseState::Dirty {
            reason: DirtyReason::SandboxKilled(job_11)
        })
    );

    checker
        .fail_slots
        .insert(mig_a, HealthError::new("Xid 79: GPU fallen off the bus"));
    let st = mgr
        .scrub_and_health_check(&mig_a, &mut scrubber, &mut checker)
        .unwrap();
    assert!(st.is_faulted());
    assert_eq!(mgr.faulted_slots(), vec![mig_a]);
    assert!(matches!(
        mgr.assign(&mig_a, JobId::new(1, 12)),
        Err(ScrubManagerError::NotAssignable { .. })
    ));

    // Explicit operator recovery moves Faulted -> Dirty (never directly to Clean!),
    // then passing scrub + health check returns it to Clean for Job 12!
    mgr.reclaim_faulted_for_rescrub(&mig_a).unwrap();
    assert!(mgr.state(&mig_a).unwrap().is_dirty());
    assert!(matches!(
        mgr.assign(&mig_a, JobId::new(1, 12)),
        Err(ScrubManagerError::NotAssignable { .. })
    ));

    checker.fail_slots.remove(&mig_a);
    let st = mgr
        .scrub_and_health_check(&mig_a, &mut scrubber, &mut checker)
        .unwrap();
    assert!(st.is_clean());
    mgr.assign(&mig_a, JobId::new(1, 12)).unwrap();

    // 6. Transient scrub error returns to Dirty (retryable); hardware scrub fault quarantines!
    scrubber.fail_slots.insert(
        whole_gpu,
        ScrubError::Transient("busy device handle".into()),
    );
    let st = mgr
        .scrub_and_health_check(&whole_gpu, &mut scrubber, &mut checker)
        .unwrap();
    assert!(st.is_dirty());

    scrubber.fail_slots.insert(
        whole_gpu,
        ScrubError::HardwareFault("uncorrectable SRAM ECC failure".into()),
    );
    let st = mgr
        .scrub_and_health_check(&whole_gpu, &mut scrubber, &mut checker)
        .unwrap();
    assert!(st.is_faulted());

    // 7. Corrupted clean mark on disk OR host reboot (boot_2) forces Dirty on startup!
    let mig_b_file = tmp.path.join(mig_b.stable_filename());
    assert!(mig_b_file.is_file());
    fs::write(&mig_b_file, "corrupted-half-written-file").unwrap();
    let store = mgr.into_store();
    let mgr_corrupt = GpuScrubManager::new([mig_b], boot_1, store);
    assert!(mgr_corrupt.state(&mig_b).unwrap().is_dirty());

    let mut mgr_reboot_prep = GpuScrubManager::new([mig_b], boot_1, mgr_corrupt.into_store());
    scrubber.fail_slots.clear();
    mgr_reboot_prep
        .scrub_and_health_check(&mig_b, &mut scrubber, &mut checker)
        .unwrap();
    assert!(mgr_reboot_prep.state(&mig_b).unwrap().is_clean());
    // Reboot with boot_2 invalidates boot_1's clean mark!
    let mgr_rebooted = GpuScrubManager::new([mig_b], boot_2, mgr_reboot_prep.into_store());
    assert!(mgr_rebooted.state(&mig_b).unwrap().is_dirty());
}
