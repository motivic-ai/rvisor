#![forbid(unsafe_code)]

//! Integration tests for Wave 4 active-CUDA context guard (`has_active_cuda_context`)
//! and in-place GPU rollback (`GpuSnapshotOrchestrator::rollback_in_place`) under the
//! same warden process and broker connection.

use std::time::Duration;

use rvisor_kernel_core::{ExtentRun, GuestRange};
use rvisor_warden_gpu::nvidia::{GateState, GpuUuid, HostGpuConfig, MockNvidiaBroker, NvidiaProxy};
use rvisor_warden_gpu::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use rvisor_warden_gpu::passthrough::CapabilityMask;
use rvisor_warden_gpu::pinned::{
    AddressSpaceId, ExtentMemoryOps, PinnedError, PinnedExtentTracker,
};
use rvisor_warden_gpu::snapshot::{
    CheckpointStorageMode, CudaCheckpointDriver, DeviceMappingFault, GpuSnapshotOrchestrator,
    InMemoryCustomStorageSink, MockCudaCheckpointDriver, MockCudaProcessState,
    MockSandboxProcessControl, RollbackTarget, SandboxProcessControl, SnapshotConfig,
    SnapshotError, TaskInfo,
};

struct NoopBacking;

impl ExtentMemoryOps for NoopBacking {
    fn is_extent_shared(&self, _: ExtentRun) -> bool {
        false
    }
    fn break_sharing(
        &mut self,
        _: AddressSpaceId,
        _: GuestRange,
        e: ExtentRun,
    ) -> Result<ExtentRun, PinnedError> {
        Ok(e)
    }
    fn read_extent(&self, _: ExtentRun, out: &mut [u8]) -> Result<(), PinnedError> {
        out.fill(0xCD);
        Ok(())
    }
    fn alloc_private_extent_copy(
        &mut self,
        _: AddressSpaceId,
        _: GuestRange,
        _: &[u8],
    ) -> Result<ExtentRun, PinnedError> {
        Err(PinnedError::BackingError("unused".into()))
    }
}

fn h100_config(host_uuid: GpuUuid, driver_version: &str, pci_device_id: u16) -> HostGpuConfig {
    HostGpuConfig {
        host_minor: 0,
        host_gpu_id: 0x0000_1300,
        uuid: host_uuid,
        guest_uuid: Some(host_uuid),
        pci_domain: 0,
        pci_bus: 0x13,
        pci_slot: 0,
        pci_function: 0,
        guest_pci: None,
        pci_vendor_id: 0x10de,
        pci_device_id,
        total_vram_bytes: 80 * 1024 * 1024 * 1024,
        model_name: "NVIDIA H100 80GB HBM3".into(),
        driver_version: driver_version.into(),
        mig_slice: None,
    }
}

fn populate_cuda_tree(proxy: &NvidiaProxy<MockNvidiaBroker>, client: u32, vram_bytes: u64) {
    proxy.with_object_tree_mut(|t| {
        let c = RmClientHandle(client);
        t.create_client(c).unwrap();
        t.alloc_object(
            c,
            RmObjectHandle(c.0),
            RmObjectHandle(1),
            RmObjectKind::Device {
                virtual_gpu_index: 0,
            },
        )
        .unwrap();
        t.alloc_object(
            c,
            RmObjectHandle(1),
            RmObjectHandle(2),
            RmObjectKind::ComputeContext,
        )
        .unwrap();
        t.alloc_object(
            c,
            RmObjectHandle(1),
            RmObjectHandle(3),
            RmObjectKind::DeviceMemory { bytes: vram_bytes },
        )
        .unwrap();
    });
}

fn new_h100_proxy(
    host_uuid: GpuUuid,
    driver_version: &str,
    pci_device_id: u16,
) -> NvidiaProxy<MockNvidiaBroker> {
    let cfg = h100_config(host_uuid, driver_version, pci_device_id);
    NvidiaProxy::new(
        MockNvidiaBroker::new(vec![cfg.clone()]),
        vec![cfg],
        CapabilityMask::DEFAULT_COMPUTE,
    )
}

#[test]
fn in_place_rollback_to_gpu_snapshot_restores_vram_tree_and_preserves_broker() {
    let gpu_uuid = GpuUuid([0x41; 16]);
    let proxy = new_h100_proxy(gpu_uuid, "580.95.05", 0x2330);

    // Fresh sandbox has no active CUDA context -> gpu=False snapshot is safe.
    assert!(!proxy.has_active_cuda_context());

    // Phase 1: Initialize CUDA process 100 with 16 MiB VRAM pattern 0x11 and snapshot S1.
    let ctl1 = proxy.open_ctl(0).unwrap();
    let gpu1 = proxy.open_gpu(0, 0).unwrap();
    populate_cuda_tree(&proxy, 0xC001, 16 * 1024 * 1024);
    assert!(proxy.has_active_cuda_context());

    let mut proc_ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 8 * 1024 * 1024);
    proc_ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl1.guest_fd, gpu1.guest_fd],
    });
    proc_ctrl.add_task(TaskInfo {
        tid: 200,
        tgid: 200,
        is_leader: true,
        open_device_fds: Vec::new(),
    });

    let mut driver = MockCudaCheckpointDriver::new(true);
    let s1_vram = vec![0x11u8; 4096];
    driver.register_process(100, gpu_uuid, s1_vram.clone(), Some(101));

    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
    let pinned = PinnedExtentTracker::new();
    let (snap_s1, _) = orch
        .live_snapshot_and_resume(
            &proxy,
            &pinned,
            &NoopBacking,
            &mut proc_ctrl,
            &mut driver,
            None,
        )
        .unwrap();
    assert_eq!(proxy.gate().state(), GateState::Open);

    // Phase 2: Sandbox moves forward to state S2: extra RM client/VRAM (64 MiB),
    // different VRAM payload 0x22, extra FD, and a parked/locked state.
    let extra_ctl = proxy.open_ctl(0).unwrap();
    populate_cuda_tree(&proxy, 0xC002, 64 * 1024 * 1024);
    assert_eq!(proxy.tracked_gpu_bytes(), 80 * 1024 * 1024);
    driver.register_process(100, gpu_uuid, vec![0x22u8; 4096], Some(101));
    // Simulate a process currently locked by an interrupted operation.
    driver.lock_process(100, Duration::from_secs(1)).unwrap();
    assert_eq!(
        driver.process_state(100),
        Some(MockCudaProcessState::Locked)
    );

    // Phase 3: Roll back in place under the SAME proxy & broker to S1.
    let report = orch
        .rollback_in_place_to_gpu_snapshot(&snap_s1, &proxy, &mut proc_ctrl, &mut driver, None)
        .unwrap();

    assert_eq!(report.torn_down_tgids, vec![100]);
    assert_eq!(report.reset.closed_fds, 3);
    assert_eq!(report.reset.cleared_rm_objects, 8);
    let restore = report
        .restore
        .expect("GPU snapshot rollback produces RestoreReport");
    assert_eq!(restore.restored_tgids, vec![100]);
    assert_eq!(proc_ctrl.memory_headroom_bytes(), 0);
    assert!(!proc_ctrl.is_world_stopped());
    assert_eq!(proxy.gate().state(), GateState::Open);

    // S1's exact VRAM and RM object tree are restored; S2's extra objects are gone.
    assert_eq!(
        driver.process_state(100),
        Some(MockCudaProcessState::Running)
    );
    assert_eq!(driver.process_vram(100), Some(s1_vram.as_slice()));
    assert_eq!(proxy.tracked_gpu_bytes(), 16 * 1024 * 1024);
    assert!(proxy.has_active_cuda_context());
    assert_ne!(extra_ctl.guest_fd, ctl1.guest_fd);

    // Broker connection is still alive and accepts fresh device opens after rollback.
    let fresh = proxy.open_ctl(0).unwrap();
    proxy.close_fd(fresh.guest_fd).unwrap();
}

#[test]
fn in_place_rollback_to_custom_storage_snapshot_with_uuid_remapping() {
    let src_uuid = GpuUuid([0x51; 16]);
    let dst_uuid = GpuUuid([0x52; 16]);

    // Capture a CustomStorage snapshot on source GPU `src_uuid`.
    let src_proxy = new_h100_proxy(src_uuid, "580.95.05", 0x2330);
    let src_ctl = src_proxy.open_ctl(0).unwrap();
    populate_cuda_tree(&src_proxy, 0xC100, 32 * 1024 * 1024);

    let mut src_ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 4 * 1024 * 1024);
    src_ctrl.add_task(TaskInfo {
        tid: 300,
        tgid: 300,
        is_leader: true,
        open_device_fds: vec![src_ctl.guest_fd],
    });
    let mut src_driver = MockCudaCheckpointDriver::new(false);
    let expected_vram = vec![0x7Au8; 8192];
    src_driver.register_process(300, src_uuid, expected_vram.clone(), Some(301));

    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig {
        storage_mode: CheckpointStorageMode::CustomStorage,
        ..SnapshotConfig::default()
    });
    let mut sink = InMemoryCustomStorageSink::default();
    let pinned = PinnedExtentTracker::new();
    let (snap, _) = orch
        .live_snapshot_and_resume(
            &src_proxy,
            &pinned,
            &NoopBacking,
            &mut src_ctrl,
            &mut src_driver,
            Some(&mut sink),
        )
        .unwrap();

    // Target sandbox is running a different CUDA workload on `dst_uuid` (same H100 PCI ID & driver).
    let dst_proxy = new_h100_proxy(dst_uuid, "580.95.05", 0x2330);
    let dst_ctl = dst_proxy.open_ctl(0).unwrap();
    populate_cuda_tree(&dst_proxy, 0xC999, 8 * 1024 * 1024);
    let mut dst_ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 4 * 1024 * 1024);
    dst_ctrl.add_task(TaskInfo {
        tid: 400,
        tgid: 400,
        is_leader: true,
        open_device_fds: vec![dst_ctl.guest_fd],
    });
    let mut dst_driver = MockCudaCheckpointDriver::new(false);
    dst_driver.register_process(400, dst_uuid, vec![0xEEu8; 2048], Some(401));

    // Roll back target sandbox in place to `snap` with CustomStorage + UUID remapping.
    let report = orch
        .rollback_in_place_to_gpu_snapshot(
            &snap,
            &dst_proxy,
            &mut dst_ctrl,
            &mut dst_driver,
            Some(&sink),
        )
        .unwrap();

    assert_eq!(report.torn_down_tgids, vec![400]);
    assert_eq!(dst_driver.process_state(400), None);
    assert_eq!(
        dst_driver.process_state(300),
        Some(MockCudaProcessState::Running)
    );
    assert_eq!(dst_driver.process_gpu_uuid(300), Some(dst_uuid));
    assert_eq!(dst_driver.process_vram(300), Some(expected_vram.as_slice()));
    assert_eq!(dst_proxy.tracked_gpu_bytes(), 32 * 1024 * 1024);
    assert_eq!(dst_proxy.gate().state(), GateState::Open);
}

#[test]
fn in_place_rollback_to_non_gpu_clears_cuda_state_and_allows_fresh_cuda_init() {
    let gpu_uuid = GpuUuid([0x61; 16]);
    let proxy = new_h100_proxy(gpu_uuid, "580.95.05", 0x2330);

    let ctl = proxy.open_ctl(0).unwrap();
    let uvm = proxy.open_uvm(0).unwrap();
    populate_cuda_tree(&proxy, 0xC300, 12 * 1024 * 1024);
    assert!(proxy.has_active_cuda_context());

    let mut proc_ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 4 * 1024 * 1024);
    proc_ctrl.set_memory_headroom(16 * 1024 * 1024);
    proc_ctrl.set_spill_window(Some(8 * 1024 * 1024));
    proc_ctrl.add_task(TaskInfo {
        tid: 500,
        tgid: 500,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, uvm.guest_fd],
    });
    let mut driver = MockCudaCheckpointDriver::new(true);
    driver.register_process(500, gpu_uuid, vec![0x99u8; 4096], Some(501));

    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
    let report = orch
        .rollback_in_place_to_non_gpu(&proxy, &mut proc_ctrl, &mut driver)
        .unwrap();

    assert_eq!(report.torn_down_tgids, vec![500]);
    assert_eq!(report.reset.closed_fds, 2);
    assert_eq!(report.reset.cleared_rm_objects, 4);
    assert!(report.restore.is_none());

    // Post-rollback state is 100% clean: gpu=False snapshot is allowed again!
    assert!(!proxy.has_active_cuda_context());
    assert!(proxy.passthrough().open_fds().is_empty());
    assert_eq!(proxy.tracked_gpu_bytes(), 0);
    assert_eq!(proc_ctrl.memory_headroom_bytes(), 0);
    assert_eq!(proc_ctrl.spill_window_bytes(), None);
    assert!(!proc_ctrl.is_world_stopped());
    assert_eq!(proxy.gate().state(), GateState::Open);
    assert_eq!(driver.process_state(500), None);

    // Sandbox can initialize a brand-new CUDA context immediately on the same proxy/broker.
    let new_ctl = proxy.open_ctl(0).unwrap();
    let new_gpu = proxy.open_gpu(0, 0).unwrap();
    populate_cuda_tree(&proxy, 0xC400, 4 * 1024 * 1024);
    assert!(proxy.has_active_cuda_context());
    assert_eq!(proxy.tracked_gpu_bytes(), 4 * 1024 * 1024);
    proxy.close_fd(new_gpu.guest_fd).unwrap();
    proxy.close_fd(new_ctl.guest_fd).unwrap();
    proxy.free_rm_client(RmClientHandle(0xC400)).unwrap();
    assert!(!proxy.has_active_cuda_context());
}

#[test]
fn in_place_rollback_precheck_failure_is_nondestructive() {
    let gpu_uuid = GpuUuid([0x71; 16]);
    let snap_proxy = new_h100_proxy(gpu_uuid, "580.95.05", 0x2330);
    let snap_ctl = snap_proxy.open_ctl(0).unwrap();
    populate_cuda_tree(&snap_proxy, 0xC500, 4 * 1024 * 1024);
    let mut snap_ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 2 * 1024 * 1024);
    snap_ctrl.add_task(TaskInfo {
        tid: 600,
        tgid: 600,
        is_leader: true,
        open_device_fds: vec![snap_ctl.guest_fd],
    });
    let mut snap_driver = MockCudaCheckpointDriver::new(true);
    snap_driver.register_process(600, gpu_uuid, vec![0x33u8; 4096], Some(601));
    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
    let pinned = PinnedExtentTracker::new();
    let (h100_snap, _) = orch
        .live_snapshot_and_resume(
            &snap_proxy,
            &pinned,
            &NoopBacking,
            &mut snap_ctrl,
            &mut snap_driver,
            None,
        )
        .unwrap();

    // Live sandbox runs on a different PCI device ID (e.g. A100 0x20b2).
    let live_proxy = new_h100_proxy(GpuUuid([0x72; 16]), "580.95.05", 0x20b2);
    let live_ctl = live_proxy.open_ctl(0).unwrap();
    populate_cuda_tree(&live_proxy, 0xC600, 8 * 1024 * 1024);
    let mut live_ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 2 * 1024 * 1024);
    live_ctrl.add_task(TaskInfo {
        tid: 700,
        tgid: 700,
        is_leader: true,
        open_device_fds: vec![live_ctl.guest_fd],
    });
    let mut live_driver = MockCudaCheckpointDriver::new(true);
    live_driver.register_process(700, GpuUuid([0x72; 16]), vec![0x44u8; 4096], Some(701));

    let err = orch
        .rollback_in_place_to_gpu_snapshot(
            &h100_snap,
            &live_proxy,
            &mut live_ctrl,
            &mut live_driver,
            None,
        )
        .unwrap_err();
    assert!(matches!(err, SnapshotError::HardwareMismatch { .. }));

    // Live sandbox was NOT harmed: gate stays open, tasks running, FDs & VRAM intact.
    assert_eq!(live_proxy.gate().state(), GateState::Open);
    assert!(!live_ctrl.is_world_stopped());
    assert_eq!(live_proxy.passthrough().open_fds().len(), 1);
    assert_eq!(live_proxy.tracked_gpu_bytes(), 8 * 1024 * 1024);
    assert_eq!(live_driver.teardown_call_count, 0);
    assert_eq!(
        live_driver.process_state(700),
        Some(MockCudaProcessState::Running)
    );
}

#[test]
fn in_place_rollback_fails_closed_on_teardown_error_watchdog_and_lease_fence() {
    let gpu_uuid = GpuUuid([0x81; 16]);
    let proxy = new_h100_proxy(gpu_uuid, "580.95.05", 0x2330);
    let ctl = proxy.open_ctl(0).unwrap();
    populate_cuda_tree(&proxy, 0xC700, 4 * 1024 * 1024);

    let mut proc_ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 2 * 1024 * 1024);
    proc_ctrl.add_task(TaskInfo {
        tid: 800,
        tgid: 800,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd],
    });
    let mut driver = MockCudaCheckpointDriver::new(true);
    driver.register_process(800, gpu_uuid, vec![0x55u8; 4096], Some(801));

    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
    let pinned = PinnedExtentTracker::new();
    let (snap, _) = orch
        .live_snapshot_and_resume(
            &proxy,
            &pinned,
            &NoopBacking,
            &mut proc_ctrl,
            &mut driver,
            None,
        )
        .unwrap();

    // 1. Teardown failure leaves world stopped and gate armed (fail-closed).
    driver.fail_teardown_tgid = Some(800);
    let err = orch
        .rollback_in_place(
            RollbackTarget::NonGpu,
            &proxy,
            &mut proc_ctrl,
            &mut driver,
            None,
        )
        .unwrap_err();
    assert!(matches!(err, SnapshotError::Driver(_)));
    assert!(proc_ctrl.is_world_stopped());
    assert_eq!(proxy.gate().state(), GateState::Armed);

    // 2. Restore-thread fault watchdog during rollback fails closed.
    driver.fail_teardown_tgid = None;
    driver.inject_fault_during_restore = Some(DeviceMappingFault {
        tgid: 800,
        tid: 801,
        fault_addr: 0xDEAD_BEEF,
    });
    let err = orch
        .rollback_in_place_to_gpu_snapshot(&snap, &proxy, &mut proc_ctrl, &mut driver, None)
        .unwrap_err();
    assert!(matches!(
        err,
        SnapshotError::RestoreThreadFaulted {
            tgid: 800,
            tid: 801,
            fault_addr: 0xDEAD_BEEF
        }
    ));
    assert!(proc_ctrl.is_world_stopped());
    assert_eq!(proxy.gate().state(), GateState::Armed);

    // 3. Lease fence immediately aborts rollback with SnapshotError::Fenced.
    proxy.trigger_lease_fence();
    let err = orch
        .rollback_in_place_to_non_gpu(&proxy, &mut proc_ctrl, &mut driver)
        .unwrap_err();
    assert!(matches!(err, SnapshotError::Fenced));
}
