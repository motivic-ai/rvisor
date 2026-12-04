use super::*;
use crate::nvidia::{GateState, GpuUuid, HostGpuConfig, MockNvidiaBroker};
use crate::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use crate::passthrough::CapabilityMask;
use crate::pinned::InMemoryExtentBacking;
use crate::snapshot::{
    DeviceMappingFault, MockCudaCheckpointDriver, MockCudaProcessState, MockSandboxProcessControl,
    SnapshotConfig, TaskInfo,
};

const MIB: u64 = 1024 * 1024;

fn test_gpu(minor: u32, uuid_byte: u8) -> HostGpuConfig {
    HostGpuConfig {
        host_minor: minor,
        host_gpu_id: 0x100 + minor,
        pci_domain: 0,
        pci_bus: 0x40 + minor as u8,
        pci_slot: 0,
        pci_function: 0,
        pci_vendor_id: 0x10DE,
        pci_device_id: 0x2330,
        model_name: "NVIDIA H100 80GB HBM3".into(),
        driver_version: "580.65.06".into(),
        uuid: GpuUuid([uuid_byte; 16]),
        total_vram_bytes: 80 * 1024 * MIB,
        mig_slice: None,
        guest_uuid: None,
        guest_pci: None,
    }
}

fn setup_prepared_source() -> (
    GpuMigrationSource,
    NvidiaProxy<MockNvidiaBroker>,
    InMemoryExtentBacking,
    PinnedExtentTracker,
    MockSandboxProcessControl,
    MockCudaCheckpointDriver,
) {
    let src_gpu = test_gpu(0, 0x11);
    let src_uuid = src_gpu.uuid;
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    src_proxy.with_object_tree_mut(|tree| {
        let c = RmClientHandle(0xC100);
        let root = RmObjectHandle(0xC100);
        tree.create_client(c).unwrap();
        let dev = RmObjectHandle(0xC101);
        tree.alloc_object(
            c,
            root,
            dev,
            RmObjectKind::Device {
                virtual_gpu_index: 0,
            },
        )
        .unwrap();
        tree.alloc_object(c, dev, RmObjectHandle(0xC102), RmObjectKind::ComputeContext)
            .unwrap();
        tree.alloc_object(
            c,
            dev,
            RmObjectHandle(0xC103),
            RmObjectKind::DeviceMemory { bytes: MIB },
        )
        .unwrap();
    });

    let backing = InMemoryExtentBacking::new();
    let pinned = PinnedExtentTracker::new();
    let mut ctrl = MockSandboxProcessControl::new(8 * MIB, 2 * MIB);
    ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    let mut driver = MockCudaCheckpointDriver::new(true);
    driver.register_process(100, src_uuid, vec![0x42; MIB as usize], Some(102));

    let dst_gpu = test_gpu(2, 0x88);
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = GpuTargetCapabilities {
        target_supports_gpu: true,
        target_gpus: dst_proxy.assigned_gpus().to_vec(),
        target_gpu_class: Some(gpu_class_for_assigned(&dst_proxy.assigned_gpus()[0])),
    };

    let mut source = GpuMigrationSource::new(
        901,
        1,
        10,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    source.prepare(&src_proxy, &pinned, &target_caps).unwrap();
    (source, src_proxy, backing, pinned, ctrl, driver)
}

#[test]
fn post_snapshot_export_error_rolls_back_frozen_source_cleanly() {
    let (mut source, proxy, backing, pinned, mut ctrl, mut driver) = setup_prepared_source();

    let err = source
        .checkpoint_and_freeze_with_exporter(
            &proxy,
            &pinned,
            &backing,
            &mut ctrl,
            &mut driver,
            None,
            false,
            |_| {
                Err(GpuMigrationError::PinnedRangeInvalid(
                    "injected post-snapshot pinned export failure".into(),
                ))
            },
        )
        .unwrap_err();
    assert!(matches!(err, GpuMigrationError::PinnedRangeInvalid(_)));
    // take_snapshot did lock/checkpoint, then immediate rollback unfroze the sandbox!
    assert_eq!(driver.lock_call_count, 1);
    assert_eq!(source.phase(), GpuMigrationPhase::Prepared);
    assert!(source.frozen_image.is_none());
    assert!(!ctrl.is_world_stopped());
    assert_eq!(proxy.gate().state(), GateState::Open);
    assert_eq!(ctrl.memory_headroom_bytes(), 0);
    assert_eq!(
        driver.process_state(100),
        Some(MockCudaProcessState::Running)
    );
    assert_eq!(
        source
            .abort_and_resume_source(&proxy, &mut ctrl, &mut driver, None)
            .unwrap(),
        None
    );
    assert_eq!(source.phase(), GpuMigrationPhase::Aborted);
}

#[test]
fn post_snapshot_export_error_with_failed_rollback_preserves_frozen_state_for_recovery() {
    let (mut source, proxy, backing, pinned, mut ctrl, mut driver) = setup_prepared_source();
    // Force the automatic rollback's restore_process call to fail once with a restore-thread fault.
    driver.inject_fault_during_restore = Some(DeviceMappingFault {
        tgid: 100,
        tid: 102,
        fault_addr: 0x1000,
    });

    let err = source
        .checkpoint_and_freeze_with_exporter(
            &proxy,
            &pinned,
            &backing,
            &mut ctrl,
            &mut driver,
            None,
            false,
            |_| {
                Err(GpuMigrationError::PinnedRangeInvalid(
                    "injected post-snapshot pinned export failure".into(),
                ))
            },
        )
        .unwrap_err();
    assert!(matches!(err, GpuMigrationError::PinnedRangeInvalid(_)));
    // Because automatic rollback failed, state must stay FrozenCheckpointed with
    // cached image, stopped world, and armed gate so caller can retry or terminate.
    assert_eq!(source.phase(), GpuMigrationPhase::FrozenCheckpointed);
    assert!(source.frozen_image.is_some());
    assert!(ctrl.is_world_stopped());
    assert_eq!(proxy.gate().state(), GateState::Armed);

    // Clear fault latch on ctrl and recover via abort_and_resume_source.
    let _ = ctrl.drain_device_mapping_faults();
    let report = source
        .abort_and_resume_source(&proxy, &mut ctrl, &mut driver, None)
        .unwrap()
        .expect("retry abort_and_resume_source should resume the frozen image");
    assert_eq!(report.restored_tgids, vec![100]);
    assert_eq!(source.phase(), GpuMigrationPhase::Aborted);
    assert!(!ctrl.is_world_stopped());
    assert_eq!(proxy.gate().state(), GateState::Open);
    assert_eq!(ctrl.memory_headroom_bytes(), 0);
    assert_eq!(
        driver.process_state(100),
        Some(MockCudaProcessState::Running)
    );
}
