#![forbid(unsafe_code)]

//! Integration tests for M11 L8 GPU live migration (`rvisor_warden_gpu::migration`):
//! checkpoint, wire framing (`"RVGM"` v1), move, target validation, UUID
//! remapping, restore, source abort/resume, non-blocking lease-loss fencing,
//! and post-commit GPU scrub handoff.

use rvisor_kernel_core::GuestRange;
use rvisor_protocol::{GpuClass, JobId};
use rvisor_warden_gpu::migration::{
    GPU_MIGRATION_MAGIC, GPU_MIGRATION_VERSION, GpuMigrationError, GpuMigrationPayload,
    GpuMigrationPhase, GpuMigrationSource, GpuMigrationTarget, GpuTargetCapabilities,
    GpuTargetPhase, MAX_PINNED_MIGRATION_RANGES, MIGRATION_PAGE_SIZE, PinnedMigrationRange,
    check_migration_eligibility, coalesce_pinned_migration_ranges, export_pinned_migration_ranges,
    gpu_class_for_assigned, plan_gpu_migration_target, total_pinned_migration_bytes,
};
use rvisor_warden_gpu::nvidia::{
    AssignedGpu, GateState, GpuUuid, HostGpuConfig, MigSliceAssignment, MockNvidiaBroker,
    NvidiaProxy,
};
use rvisor_warden_gpu::object_tree::{
    NonCheckpointableReason, RmClientHandle, RmObjectHandle, RmObjectKind,
};
use rvisor_warden_gpu::passthrough::CapabilityMask;
use rvisor_warden_gpu::pinned::{AddressSpaceId, InMemoryExtentBacking, PinnedExtentTracker};
use rvisor_warden_gpu::scrub::{
    GpuScrubManager, GpuSlotKey, MemoryCleanMarkStore, MockGpuHealthChecker, MockGpuScrubber,
};
use rvisor_warden_gpu::snapshot::{
    CheckpointStorageMode, DeviceMappingFault, GpuHardwareSpec, GpuSnapshotOrchestrator,
    InMemoryCustomStorageSink, MockCudaCheckpointDriver, MockCudaProcessState,
    MockSandboxProcessControl, SandboxProcessControl, SnapshotConfig, TaskInfo,
};

const MIB: u64 = 1024 * 1024;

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
        total_vram_bytes: 80 * 1024 * MIB,
        mig_slice: None,
        guest_uuid: None,
        guest_pci: None,
    }
}

fn seed_checkpointable_vram(
    proxy: &NvidiaProxy<MockNvidiaBroker>,
    client: u32,
    virtual_gpu_index: u32,
    vram_bytes: u64,
) {
    proxy.with_object_tree_mut(|tree| {
        let c = RmClientHandle(client);
        let root = RmObjectHandle(client);
        tree.create_client(c).unwrap();
        let dev = RmObjectHandle(client + 1);
        tree.alloc_object(c, root, dev, RmObjectKind::Device { virtual_gpu_index })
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

fn deterministic_weights(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i.wrapping_mul(31).wrapping_add(seed as usize)) & 0xFF) as u8)
        .collect()
}

fn make_target_caps(gpus: &[AssignedGpu], include_class: bool) -> GpuTargetCapabilities {
    GpuTargetCapabilities {
        target_supports_gpu: true,
        target_gpus: gpus.to_vec(),
        target_gpu_class: if include_class {
            gpus.first().map(gpu_class_for_assigned)
        } else {
            None
        },
    }
}

// ---------------------------------------------------------------------------
// 1. Single-GPU & Multi-GPU End-to-End Live Migration + Scrub Handoff
// ---------------------------------------------------------------------------

#[test]
fn single_gpu_live_migration_with_uuid_remap_and_scrub_handoff() {
    let vram_size = 4 * MIB;
    let base_limit = 10 * MIB;
    let base_usage = 8 * MIB;

    let src_gpu = h100_gpu(0, 0x100, 0x11);
    let src_uuid = src_gpu.uuid;
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    seed_checkpointable_vram(&src_proxy, 0xC100, 0, vram_size);

    let mut backing = InMemoryExtentBacking::new();
    let mut pinned = PinnedExtentTracker::new();
    let dma_range = GuestRange::new(0x1000_0000, 4096);
    let dma_ext = backing.alloc_extent(AddressSpaceId(1), dma_range, vec![0xAB; 4096], false);
    pinned
        .pin_range(
            gpu0.broker_fd,
            AddressSpaceId(1),
            dma_range,
            dma_ext,
            None,
            &mut backing,
        )
        .unwrap();

    let mut src_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    src_ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    src_ctrl.add_task(TaskInfo {
        tid: 200,
        tgid: 200,
        is_leader: true,
        open_device_fds: vec![],
    });

    let weights = deterministic_weights(vram_size as usize, 7);
    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(100, src_uuid, weights.clone(), Some(102));

    // Target worker with a different physical H100 GPU.
    let dst_gpu = h100_gpu(3, 0x400, 0x99);
    let dst_uuid = dst_gpu.uuid;
    assert_ne!(src_uuid, dst_uuid);
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = make_target_caps(dst_proxy.assigned_gpus(), true);

    let move_id = 42;
    let placement_epoch = 7;
    let source_worker_id = 1001;

    let mut source = GpuMigrationSource::new(
        move_id,
        placement_epoch,
        source_worker_id,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    assert_eq!(source.phase(), GpuMigrationPhase::Idle);

    // Step 1: Prepare.
    let plan = source.prepare(&src_proxy, &pinned, &target_caps).unwrap();
    assert_eq!(source.phase(), GpuMigrationPhase::Prepared);
    assert_eq!(plan.move_id, move_id);
    assert_eq!(plan.placement_epoch, placement_epoch);
    assert_eq!(plan.remapping.map_uuid(src_uuid), Some(dst_uuid));
    assert_eq!(plan.tracked_vram_bytes, vram_size);
    assert_eq!(
        plan.initial_pinned_ranges,
        vec![PinnedMigrationRange::new(1, 0x1000_0000, 4096).unwrap()]
    );
    assert_eq!(src_driver.lock_call_count, 0);

    // Step 2: Checkpoint & freeze -> wire encode.
    let payload = source
        .checkpoint_and_freeze(
            &src_proxy,
            &pinned,
            &backing,
            &mut src_ctrl,
            &mut src_driver,
            None,
        )
        .unwrap();
    assert_eq!(source.phase(), GpuMigrationPhase::FrozenCheckpointed);
    let wire_bytes = payload.encode().unwrap();
    assert_eq!(&wire_bytes[..4], &GPU_MIGRATION_MAGIC);

    // Step 3: Target verify & restore.
    let mut target = GpuMigrationTarget::new(
        move_id,
        placement_epoch,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    assert_eq!(target.phase(), GpuTargetPhase::Idle);

    let verified_remap = target.verify_payload(&wire_bytes, &target_caps).unwrap();
    assert_eq!(target.phase(), GpuTargetPhase::Verified);
    assert_eq!(verified_remap.map_uuid(src_uuid), Some(dst_uuid));

    let mut dst_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    let mut dst_driver = MockCudaCheckpointDriver::new(true);
    let restore_report = target
        .restore_and_activate(&dst_proxy, &mut dst_ctrl, &mut dst_driver, None)
        .unwrap();
    assert_eq!(target.phase(), GpuTargetPhase::Restored);
    assert_eq!(restore_report.move_id, move_id);
    assert_eq!(restore_report.placement_epoch, placement_epoch);
    assert_eq!(restore_report.source_worker_id, source_worker_id);
    assert_eq!(restore_report.restore_report.restored_tgids, vec![100]);
    assert_eq!(
        restore_report.restore_report.dropped_headroom_bytes,
        vram_size
    );
    assert_eq!(dst_ctrl.memory_headroom_bytes(), 0);
    assert_eq!(dst_ctrl.memory_usage_bytes(), base_usage);
    assert_eq!(dst_proxy.gate().state(), GateState::Open);
    assert_eq!(
        dst_driver.process_state(100),
        Some(MockCudaProcessState::Running)
    );
    assert_eq!(dst_driver.process_gpu_uuid(100), Some(dst_uuid));
    assert_eq!(dst_driver.process_vram(100), Some(weights.as_slice()));

    // Step 4: Source commit & hand released GpuSlotKey to GpuScrubManager.
    let commit = source.commit_and_release_source(&src_proxy).unwrap();
    assert_eq!(source.phase(), GpuMigrationPhase::Committed);
    assert_eq!(commit.move_id, move_id);
    assert_eq!(commit.placement_epoch, placement_epoch);
    let expected_slot = GpuSlotKey::whole_gpu(0, src_uuid);
    assert_eq!(commit.released_slots, vec![expected_slot]);

    // Verify slot transitions cleanly through GpuScrubManager: Assigned -> Dirty -> Clean.
    let job_id = JobId::new(1, 77);
    let mut scrub_mgr = GpuScrubManager::new(
        vec![expected_slot],
        "boot-migration-test",
        MemoryCleanMarkStore::new(),
    );
    let mut scrubber = MockGpuScrubber::new();
    let mut checker = MockGpuHealthChecker::new();
    scrub_mgr
        .scrub_and_health_check(&expected_slot, &mut scrubber, &mut checker)
        .unwrap();
    scrub_mgr.assign(&expected_slot, job_id).unwrap();

    for slot in &commit.released_slots {
        scrub_mgr.release_on_exit(slot, job_id).unwrap();
        assert!(scrub_mgr.state(slot).unwrap().is_dirty());
        scrub_mgr
            .scrub_and_health_check(slot, &mut scrubber, &mut checker)
            .unwrap();
        assert!(scrub_mgr.state(slot).unwrap().is_clean());
    }
}

#[test]
fn multi_gpu_two_cards_live_migration_with_uuid_remap_and_scrub_handoff() {
    let vram_per_gpu = 2 * MIB;
    let total_vram = 2 * vram_per_gpu;
    let base_limit = 16 * MIB;
    let base_usage = 8 * MIB;

    let src_gpu0 = h100_gpu(0, 0x100, 0x21);
    let src_gpu1 = h100_gpu(1, 0x101, 0x22);
    let src_uuid0 = src_gpu0.uuid;
    let src_uuid1 = src_gpu1.uuid;
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu0.clone(), src_gpu1.clone()]),
        vec![src_gpu0, src_gpu1],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    let gpu1 = src_proxy.open_gpu(0, 1).unwrap();
    seed_checkpointable_vram(&src_proxy, 0xC100, 0, vram_per_gpu);
    seed_checkpointable_vram(&src_proxy, 0xC200, 1, vram_per_gpu);

    let backing = InMemoryExtentBacking::new();
    let pinned = PinnedExtentTracker::new();

    let mut src_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    src_ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    src_ctrl.add_task(TaskInfo {
        tid: 200,
        tgid: 200,
        is_leader: true,
        open_device_fds: vec![gpu1.guest_fd],
    });

    let weights0 = deterministic_weights(vram_per_gpu as usize, 0x11);
    let weights1 = deterministic_weights(vram_per_gpu as usize, 0x22);
    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(100, src_uuid0, weights0.clone(), Some(102));
    src_driver.register_process(200, src_uuid1, weights1.clone(), Some(202));

    // Target worker with two different physical H100 GPUs (minors 4 and 5).
    let dst_gpu0 = h100_gpu(4, 0x500, 0xA1);
    let dst_gpu1 = h100_gpu(5, 0x501, 0xA2);
    let dst_uuid0 = dst_gpu0.uuid;
    let dst_uuid1 = dst_gpu1.uuid;
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu0.clone(), dst_gpu1.clone()]),
        vec![dst_gpu0, dst_gpu1],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = make_target_caps(dst_proxy.assigned_gpus(), true);

    let mut source = GpuMigrationSource::new(
        99,
        3,
        500,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    let plan = source.prepare(&src_proxy, &pinned, &target_caps).unwrap();
    assert_eq!(plan.remapping.map_uuid(src_uuid0), Some(dst_uuid0));
    assert_eq!(plan.remapping.map_uuid(src_uuid1), Some(dst_uuid1));
    assert_eq!(plan.tracked_vram_bytes, total_vram);

    let payload = source
        .checkpoint_and_freeze(
            &src_proxy,
            &pinned,
            &backing,
            &mut src_ctrl,
            &mut src_driver,
            None,
        )
        .unwrap();
    let wire_bytes = payload.encode().unwrap();

    let mut target = GpuMigrationTarget::new(
        99,
        3,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    let remap = target.verify_payload(&wire_bytes, &target_caps).unwrap();
    assert_eq!(remap.map_uuid(src_uuid0), Some(dst_uuid0));
    assert_eq!(remap.map_uuid(src_uuid1), Some(dst_uuid1));

    let mut dst_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    let mut dst_driver = MockCudaCheckpointDriver::new(true);
    let report = target
        .restore_and_activate(&dst_proxy, &mut dst_ctrl, &mut dst_driver, None)
        .unwrap();
    assert_eq!(report.restore_report.restored_tgids, vec![100, 200]);
    assert_eq!(dst_driver.process_gpu_uuid(100), Some(dst_uuid0));
    assert_eq!(dst_driver.process_gpu_uuid(200), Some(dst_uuid1));
    assert_eq!(dst_driver.process_vram(100), Some(weights0.as_slice()));
    assert_eq!(dst_driver.process_vram(200), Some(weights1.as_slice()));
    assert_eq!(dst_ctrl.memory_headroom_bytes(), 0);
    assert_eq!(dst_proxy.gate().state(), GateState::Open);

    let commit = source.commit_and_release_source(&src_proxy).unwrap();
    assert_eq!(
        commit.released_slots,
        vec![
            GpuSlotKey::whole_gpu(0, src_uuid0),
            GpuSlotKey::whole_gpu(1, src_uuid1),
        ]
    );
}

// ---------------------------------------------------------------------------
// 2. Custom-Storage End-to-End Migration
// ---------------------------------------------------------------------------

#[test]
fn custom_storage_mode_live_migration_roundtrip() {
    let vram_size = 2 * MIB;
    let base_limit = 6 * MIB;
    let base_usage = 5 * MIB;

    let src_gpu = h100_gpu(0, 0x100, 0x33);
    let src_uuid = src_gpu.uuid;
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    seed_checkpointable_vram(&src_proxy, 0xC100, 0, vram_size);

    let backing = InMemoryExtentBacking::new();
    let pinned = PinnedExtentTracker::new();
    let mut src_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    src_ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });

    let weights = deterministic_weights(vram_size as usize, 0x5A);
    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(100, src_uuid, weights.clone(), Some(101));

    let dst_gpu = h100_gpu(2, 0x300, 0x77);
    let dst_uuid = dst_gpu.uuid;
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = make_target_caps(dst_proxy.assigned_gpus(), true);

    let cfg = SnapshotConfig {
        storage_mode: CheckpointStorageMode::CustomStorage,
        ..SnapshotConfig::default()
    };

    let mut sink = InMemoryCustomStorageSink::new(0);
    let mut source =
        GpuMigrationSource::new(501, 2, 10, GpuSnapshotOrchestrator::new(cfg.clone())).unwrap();
    source.prepare(&src_proxy, &pinned, &target_caps).unwrap();

    let payload = source
        .checkpoint_and_freeze(
            &src_proxy,
            &pinned,
            &backing,
            &mut src_ctrl,
            &mut src_driver,
            Some(&mut sink),
        )
        .unwrap();
    assert_eq!(
        payload.snapshot_image.state.storage_mode,
        CheckpointStorageMode::CustomStorage
    );
    assert_eq!(payload.snapshot_image.state.headroom_bytes, 0);
    assert!(!payload.snapshot_image.custom_storage_extents.is_empty());

    let wire = payload.encode().unwrap();
    let mut target = GpuMigrationTarget::new(501, 2, GpuSnapshotOrchestrator::new(cfg)).unwrap();
    target.verify_payload(&wire, &target_caps).unwrap();

    let mut dst_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    let mut dst_driver = MockCudaCheckpointDriver::new(true);
    let report = target
        .restore_and_activate(&dst_proxy, &mut dst_ctrl, &mut dst_driver, Some(&sink))
        .unwrap();
    assert_eq!(report.restore_report.restored_tgids, vec![100]);
    assert_eq!(dst_driver.process_gpu_uuid(100), Some(dst_uuid));
    assert_eq!(dst_driver.process_vram(100), Some(weights.as_slice()));
    assert_eq!(dst_ctrl.memory_headroom_bytes(), 0);
    assert_eq!(dst_proxy.gate().state(), GateState::Open);
}

// ---------------------------------------------------------------------------
// 3. Pre-Prepare Refusal (UVM, MIG, Graphics, Video) with ZERO Lock Calls
// ---------------------------------------------------------------------------

#[test]
fn pre_prepare_refuses_uvm_graphics_video_and_mig_with_zero_lock_calls() {
    let dst_gpu = h100_gpu(3, 0x400, 0x99);
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = make_target_caps(dst_proxy.assigned_gpus(), true);
    let pinned = PinnedExtentTracker::new();

    // Cases 1..=3: UVM, Graphics, Video objects in RM object tree.
    let object_cases: Vec<(&str, RmObjectKind)> = vec![
        ("uvm", RmObjectKind::UvmAllocation { bytes: MIB }),
        ("graphics", RmObjectKind::GraphicsContext),
        ("video", RmObjectKind::VideoContext),
    ];

    for (label, blocker_kind) in object_cases {
        let src_gpu = h100_gpu(0, 0x100, 0x11);
        let src_uuid = src_gpu.uuid;
        let src_proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![src_gpu.clone()]),
            vec![src_gpu],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let _ctl = src_proxy.open_ctl(0).unwrap();
        let _gpu0 = src_proxy.open_gpu(0, 0).unwrap();
        seed_checkpointable_vram(&src_proxy, 0xC100, 0, MIB);
        src_proxy.with_object_tree_mut(|tree| {
            tree.alloc_object(
                RmClientHandle(0xC100),
                RmObjectHandle(0xC101),
                RmObjectHandle(0xC199),
                blocker_kind,
            )
            .unwrap();
        });

        let mut driver = MockCudaCheckpointDriver::new(true);
        driver.register_process(100, src_uuid, vec![0x42; 4096], Some(101));

        let mut source = GpuMigrationSource::new(
            10,
            1,
            1,
            GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
        )
        .unwrap();
        let err = source
            .prepare(&src_proxy, &pinned, &target_caps)
            .expect_err(&format!("{label} should be refused before prepare"));
        match err {
            GpuMigrationError::NotMigratable(reasons) => {
                assert!(
                    !reasons.is_empty(),
                    "{label}: expected at least one NonCheckpointableReason"
                );
            }
            other => panic!("{label}: expected NotMigratable, got {other:?}"),
        }
        assert_eq!(source.phase(), GpuMigrationPhase::Idle);
        assert_eq!(driver.lock_call_count, 0);
        assert_eq!(src_proxy.gate().state(), GateState::Open);
        assert_eq!(
            driver.process_state(100),
            Some(MockCudaProcessState::Running)
        );
    }

    // Case 4: MIG slice assignment.
    let mut mig_gpu = h100_gpu(0, 0x100, 0x11);
    mig_gpu.mig_slice = Some(MigSliceAssignment {
        gi_id: 1,
        ci_id: 0,
        gi_cap_minor: 20,
        ci_cap_minor: 21,
        slice_profile: "1g.10gb".into(),
        mig_uuid: GpuUuid([0x55; 16]),
        memory_bytes: 10 * 1024 * MIB,
    });
    let mig_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![mig_gpu.clone()]),
        vec![mig_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let mut driver = MockCudaCheckpointDriver::new(true);
    driver.register_process(100, GpuUuid([0x55; 16]), vec![0x42; 4096], Some(101));

    let mut source = GpuMigrationSource::new(
        11,
        1,
        1,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    let err = source
        .prepare(&mig_proxy, &pinned, &target_caps)
        .unwrap_err();
    match err {
        GpuMigrationError::NotMigratable(reasons) => {
            assert!(
                reasons
                    .iter()
                    .any(|r| matches!(r, NonCheckpointableReason::MigSliceAssigned { .. }))
            );
        }
        other => panic!("expected NotMigratable(MigSliceAssigned), got {other:?}"),
    }
    assert_eq!(source.phase(), GpuMigrationPhase::Idle);
    assert_eq!(driver.lock_call_count, 0);
    assert_eq!(mig_proxy.gate().state(), GateState::Open);
}

// ---------------------------------------------------------------------------
// 4. Target Mismatch Refusals
// ---------------------------------------------------------------------------

#[test]
fn target_compatibility_planner_refuses_all_mismatches() {
    let src_gpu = h100_gpu(0, 0x100, 0x11);
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let src_hw = GpuHardwareSpec::from_assigned(src_proxy.assigned_gpus()).unwrap();
    let src_mib = gpu_class_for_assigned(&src_proxy.assigned_gpus()[0]).memory_mib;

    let base_target_gpu = h100_gpu(2, 0x300, 0x99);
    let base_target_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![base_target_gpu.clone()]),
        vec![base_target_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let base_assigned = base_target_proxy.assigned_gpus()[0].clone();

    // 4a. target_supports_gpu = false -> TargetPlatformUnsupported (M11 Decision 6)
    let unsupported = GpuTargetCapabilities {
        target_supports_gpu: false,
        target_gpus: vec![base_assigned.clone()],
        target_gpu_class: None,
    };
    assert_eq!(
        plan_gpu_migration_target(&src_hw, Some(src_mib), &unsupported),
        Err(GpuMigrationError::TargetPlatformUnsupported)
    );

    // 4b. Different display model_name with matching PCI ID / driver / MIG profile -> accepted.
    let mut alt_model = base_assigned.clone();
    alt_model.model_name = "H100 SXM (display-only spelling)".into();
    assert!(
        plan_gpu_migration_target(
            &src_hw,
            Some(src_mib),
            &GpuTargetCapabilities {
                target_supports_gpu: true,
                target_gpus: vec![alt_model],
                target_gpu_class: None,
            }
        )
        .is_ok()
    );

    // 4c. PCI vendor/device mismatch
    let mut wrong_pci = base_assigned.clone();
    wrong_pci.pci_device_id = 0x20B2;
    assert!(matches!(
        plan_gpu_migration_target(
            &src_hw,
            Some(src_mib),
            &GpuTargetCapabilities {
                target_supports_gpu: true,
                target_gpus: vec![wrong_pci],
                target_gpu_class: None,
            }
        ),
        Err(GpuMigrationError::HardwareMismatch { .. })
    ));

    // 4d. Driver version mismatch
    let mut wrong_driver = base_assigned.clone();
    wrong_driver.driver_version = "580.99.01".into();
    assert!(matches!(
        plan_gpu_migration_target(
            &src_hw,
            Some(src_mib),
            &GpuTargetCapabilities {
                target_supports_gpu: true,
                target_gpus: vec![wrong_driver],
                target_gpu_class: None,
            }
        ),
        Err(GpuMigrationError::HardwareMismatch { .. })
    ));

    // 4e. GPU count mismatch
    let mut second_target = base_assigned.clone();
    second_target.virtual_index = 1;
    second_target.host_minor = 3;
    second_target.host_uuid = GpuUuid([0xAA; 16]);
    second_target.guest_uuid = GpuUuid([0xAA; 16]);
    assert!(matches!(
        plan_gpu_migration_target(
            &src_hw,
            Some(src_mib),
            &GpuTargetCapabilities {
                target_supports_gpu: true,
                target_gpus: vec![base_assigned.clone(), second_target],
                target_gpu_class: None,
            }
        ),
        Err(GpuMigrationError::HardwareMismatch { .. })
    ));

    // 4f. Duplicate target GPU UUIDs (2 source GPUs, 2 target GPUs sharing same UUID)
    let mut two_src_hw = src_hw.clone();
    two_src_hw.gpu_uuids.push(GpuUuid([0x12; 16]));
    let mut dup_target = base_assigned.clone();
    dup_target.virtual_index = 1;
    dup_target.host_minor = 3;
    // Same host_uuid & guest_uuid as base_assigned!
    assert!(matches!(
        plan_gpu_migration_target(
            &two_src_hw,
            Some(src_mib),
            &GpuTargetCapabilities {
                target_supports_gpu: true,
                target_gpus: vec![base_assigned.clone(), dup_target],
                target_gpu_class: None,
            }
        ),
        Err(GpuMigrationError::HardwareMismatch { .. })
    ));

    // 4g. Duplicate target physical host_uuid even if guest_uuid differs
    let mut alias_host_target = base_assigned.clone();
    alias_host_target.virtual_index = 1;
    alias_host_target.guest_uuid = GpuUuid([0xBB; 16]);
    // host_uuid still equals base_assigned.host_uuid!
    assert!(matches!(
        plan_gpu_migration_target(
            &two_src_hw,
            Some(src_mib),
            &GpuTargetCapabilities {
                target_supports_gpu: true,
                target_gpus: vec![base_assigned.clone(), alias_host_target],
                target_gpu_class: None,
            }
        ),
        Err(GpuMigrationError::HardwareMismatch { .. })
    ));

    // 4h. GpuClass mismatch (memory_mib, driver_version, pci_device_id, mig_profile)
    let matching_class = gpu_class_for_assigned(&base_assigned);
    assert!(
        plan_gpu_migration_target(
            &src_hw,
            Some(src_mib),
            &GpuTargetCapabilities {
                target_supports_gpu: true,
                target_gpus: vec![base_assigned.clone()],
                target_gpu_class: Some(matching_class.clone()),
            }
        )
        .is_ok()
    );

    let mismatched_classes = vec![
        GpuClass {
            memory_mib: matching_class.memory_mib / 2,
            ..matching_class.clone()
        },
        GpuClass {
            driver_version: "575.00.00".into(),
            ..matching_class.clone()
        },
        GpuClass {
            pci_device_id: 0x1234,
            ..matching_class.clone()
        },
        GpuClass {
            mig_profile: "1g.10gb".into(),
            ..matching_class
        },
    ];
    for bad_class in mismatched_classes {
        assert!(matches!(
            plan_gpu_migration_target(
                &src_hw,
                Some(src_mib),
                &GpuTargetCapabilities {
                    target_supports_gpu: true,
                    target_gpus: vec![base_assigned.clone()],
                    target_gpu_class: Some(bad_class),
                }
            ),
            Err(GpuMigrationError::HardwareMismatch { .. })
        ));
    }
}

// ---------------------------------------------------------------------------
// 5. M11 Demo 4 Fault Injection: Abort/Resume, Lease Fencing, Split-Brain, Identity
// ---------------------------------------------------------------------------

#[test]
fn target_crash_before_commit_aborts_and_resumes_source_cleanly() {
    let vram_size = 2 * MIB;
    let base_limit = 8 * MIB;
    let base_usage = 6 * MIB;

    let src_gpu = h100_gpu(0, 0x100, 0x11);
    let src_uuid = src_gpu.uuid;
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    seed_checkpointable_vram(&src_proxy, 0xC100, 0, vram_size);

    let backing = InMemoryExtentBacking::new();
    let pinned = PinnedExtentTracker::new();
    let mut src_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    src_ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });

    let weights = deterministic_weights(vram_size as usize, 0x33);
    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(100, src_uuid, weights.clone(), Some(102));

    let dst_gpu = h100_gpu(2, 0x300, 0x88);
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = make_target_caps(dst_proxy.assigned_gpus(), true);

    let mut source = GpuMigrationSource::new(
        77,
        5,
        10,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    source.prepare(&src_proxy, &pinned, &target_caps).unwrap();
    let _payload = source
        .checkpoint_and_freeze(
            &src_proxy,
            &pinned,
            &backing,
            &mut src_ctrl,
            &mut src_driver,
            None,
        )
        .unwrap();
    assert_eq!(source.phase(), GpuMigrationPhase::FrozenCheckpointed);
    assert_eq!(src_proxy.gate().state(), GateState::Armed);
    assert_eq!(src_ctrl.memory_headroom_bytes(), vram_size);

    // Target crashes before commit -> source aborts and resumes cleanly!
    let resume_report = source
        .abort_and_resume_source(&src_proxy, &mut src_ctrl, &mut src_driver, None)
        .unwrap()
        .expect("checkpointed source should return RestoreReport on abort");
    assert_eq!(source.phase(), GpuMigrationPhase::Aborted);
    assert_eq!(resume_report.restored_tgids, vec![100]);
    assert_eq!(resume_report.dropped_headroom_bytes, vram_size);
    assert_eq!(src_ctrl.memory_headroom_bytes(), 0);
    assert_eq!(src_ctrl.memory_usage_bytes(), base_usage);
    assert!(!src_ctrl.is_world_stopped());
    assert_eq!(src_proxy.gate().state(), GateState::Open);
    assert_eq!(
        src_driver.process_state(100),
        Some(MockCudaProcessState::Running)
    );
    assert_eq!(src_driver.process_gpu_uuid(100), Some(src_uuid));
    assert_eq!(src_driver.process_vram(100), Some(weights.as_slice()));
}

#[test]
fn lease_loss_fence_while_prepared_or_checkpointed_blocks_resume_and_freeze() {
    let vram_size = MIB;
    let base_limit = 8 * MIB;
    let base_usage = 4 * MIB;

    let dst_gpu = h100_gpu(2, 0x300, 0x88);
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = make_target_caps(dst_proxy.assigned_gpus(), true);

    // Case A: Lease fence fires while Prepared -> checkpoint_and_freeze and abort_and_resume_source refuse with Fenced.
    {
        let src_gpu = h100_gpu(0, 0x100, 0x11);
        let src_proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![src_gpu.clone()]),
            vec![src_gpu],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let ctl = src_proxy.open_ctl(0).unwrap();
        let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
        seed_checkpointable_vram(&src_proxy, 0xC100, 0, vram_size);

        let backing = InMemoryExtentBacking::new();
        let pinned = PinnedExtentTracker::new();
        let mut src_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
        src_ctrl.add_task(TaskInfo {
            tid: 100,
            tgid: 100,
            is_leader: true,
            open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
        });
        let mut src_driver = MockCudaCheckpointDriver::new(true);
        src_driver.register_process(
            100,
            GpuUuid([0x11; 16]),
            vec![0x11; vram_size as usize],
            None,
        );

        let mut source = GpuMigrationSource::new(
            88,
            1,
            10,
            GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
        )
        .unwrap();
        source.prepare(&src_proxy, &pinned, &target_caps).unwrap();
        assert_eq!(source.phase(), GpuMigrationPhase::Prepared);

        source.fence_on_lease_loss(&src_proxy);
        assert_eq!(source.phase(), GpuMigrationPhase::Fenced);
        assert!(
            src_proxy
                .passthrough()
                .in_flight_tracker()
                .is_lease_fenced()
        );
        assert_eq!(src_proxy.gate().state(), GateState::Fenced);
        assert_eq!(
            check_migration_eligibility(&src_proxy),
            Err(GpuMigrationError::Fenced)
        );

        assert_eq!(
            source.checkpoint_and_freeze(
                &src_proxy,
                &pinned,
                &backing,
                &mut src_ctrl,
                &mut src_driver,
                None,
            ),
            Err(GpuMigrationError::Fenced)
        );
        assert_eq!(
            source.abort_and_resume_source(&src_proxy, &mut src_ctrl, &mut src_driver, None),
            Err(GpuMigrationError::Fenced)
        );
        assert_eq!(src_driver.lock_call_count, 0);
    }

    // Case B: Lease fence fires while FrozenCheckpointed -> abort_and_resume_source and commit refuse with Fenced.
    {
        let src_gpu = h100_gpu(0, 0x100, 0x12);
        let src_proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![src_gpu.clone()]),
            vec![src_gpu],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let ctl = src_proxy.open_ctl(0).unwrap();
        let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
        seed_checkpointable_vram(&src_proxy, 0xC100, 0, vram_size);

        let backing = InMemoryExtentBacking::new();
        let pinned = PinnedExtentTracker::new();
        let mut src_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
        src_ctrl.add_task(TaskInfo {
            tid: 100,
            tgid: 100,
            is_leader: true,
            open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
        });
        let mut src_driver = MockCudaCheckpointDriver::new(true);
        src_driver.register_process(
            100,
            GpuUuid([0x12; 16]),
            vec![0x22; vram_size as usize],
            None,
        );

        let mut source = GpuMigrationSource::new(
            89,
            1,
            10,
            GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
        )
        .unwrap();
        source.prepare(&src_proxy, &pinned, &target_caps).unwrap();
        source
            .checkpoint_and_freeze(
                &src_proxy,
                &pinned,
                &backing,
                &mut src_ctrl,
                &mut src_driver,
                None,
            )
            .unwrap();
        assert_eq!(source.phase(), GpuMigrationPhase::FrozenCheckpointed);

        source.fence_on_lease_loss(&src_proxy);
        assert_eq!(source.phase(), GpuMigrationPhase::Fenced);
        assert!(
            src_proxy
                .passthrough()
                .in_flight_tracker()
                .is_lease_fenced()
        );

        assert_eq!(
            source.abort_and_resume_source(&src_proxy, &mut src_ctrl, &mut src_driver, None),
            Err(GpuMigrationError::Fenced)
        );
        assert_eq!(
            source.commit_and_release_source(&src_proxy),
            Err(GpuMigrationError::Fenced)
        );
    }
}

#[test]
fn post_commit_abort_refused_and_target_identity_mismatch_refused() {
    let vram_size = MIB;
    let base_limit = 8 * MIB;
    let base_usage = 4 * MIB;

    let src_gpu = h100_gpu(0, 0x100, 0x11);
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    seed_checkpointable_vram(&src_proxy, 0xC100, 0, vram_size);

    let backing = InMemoryExtentBacking::new();
    let pinned = PinnedExtentTracker::new();
    let mut src_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    src_ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(
        100,
        GpuUuid([0x11; 16]),
        vec![0x44; vram_size as usize],
        None,
    );

    let dst_gpu = h100_gpu(2, 0x300, 0x88);
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = make_target_caps(dst_proxy.assigned_gpus(), true);

    let mut source = GpuMigrationSource::new(
        123,
        9,
        10,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    source.prepare(&src_proxy, &pinned, &target_caps).unwrap();
    let payload = source
        .checkpoint_and_freeze(
            &src_proxy,
            &pinned,
            &backing,
            &mut src_ctrl,
            &mut src_driver,
            None,
        )
        .unwrap();
    let wire = payload.encode().unwrap();

    // Wrong move_id on target -> MoveIdentityMismatch.
    let mut wrong_id_target = GpuMigrationTarget::new(
        999,
        9,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    assert_eq!(
        wrong_id_target.verify_payload(&wire, &target_caps),
        Err(GpuMigrationError::MoveIdentityMismatch {
            expected_move_id: 999,
            actual_move_id: 123,
            expected_epoch: 9,
            actual_epoch: 9,
        })
    );
    assert_eq!(wrong_id_target.phase(), GpuTargetPhase::Idle);

    // Wrong placement_epoch on target -> MoveIdentityMismatch.
    let mut wrong_epoch_target = GpuMigrationTarget::new(
        123,
        10,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    assert_eq!(
        wrong_epoch_target.verify_payload(&wire, &target_caps),
        Err(GpuMigrationError::MoveIdentityMismatch {
            expected_move_id: 123,
            actual_move_id: 123,
            expected_epoch: 10,
            actual_epoch: 9,
        })
    );

    // Commit source, then attempt abort_and_resume_source -> InvalidTransition (no split-brain!).
    source.commit_and_release_source(&src_proxy).unwrap();
    assert_eq!(
        source.abort_and_resume_source(&src_proxy, &mut src_ctrl, &mut src_driver, None),
        Err(GpuMigrationError::InvalidTransition {
            from: GpuMigrationPhase::Committed,
            to: GpuMigrationPhase::Aborted,
        })
    );
}

// ---------------------------------------------------------------------------
// 6. Pinned-Range Export, Sorting, Coalescing & Wire Roundtrip
// ---------------------------------------------------------------------------

#[test]
fn pinned_range_export_sorts_coalesces_sums_and_roundtrips_on_wire() {
    let src_gpu = h100_gpu(0, 0x100, 0x11);
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    seed_checkpointable_vram(&src_proxy, 0xC100, 0, MIB);

    let mut backing = InMemoryExtentBacking::new();
    let mut pinned = PinnedExtentTracker::new();

    // Insert pins out of order across two AddressSpaceIds, including adjacent pages in space 1.
    let r_s2 = GuestRange::new(0x5000_0000, 8192);
    let e_s2 = backing.alloc_extent(AddressSpaceId(2), r_s2, vec![1; 8192], false);
    pinned
        .pin_range(
            gpu0.broker_fd,
            AddressSpaceId(2),
            r_s2,
            e_s2,
            None,
            &mut backing,
        )
        .unwrap();

    let r_s1_hi = GuestRange::new(0x2000_4000, 4096);
    let e_s1_hi = backing.alloc_extent(AddressSpaceId(1), r_s1_hi, vec![2; 4096], false);
    pinned
        .pin_range(
            gpu0.broker_fd,
            AddressSpaceId(1),
            r_s1_hi,
            e_s1_hi,
            None,
            &mut backing,
        )
        .unwrap();

    let r_s1_b = GuestRange::new(0x1000_1000, 8192);
    let e_s1_b = backing.alloc_extent(AddressSpaceId(1), r_s1_b, vec![3; 8192], false);
    pinned
        .pin_range(
            gpu0.broker_fd,
            AddressSpaceId(1),
            r_s1_b,
            e_s1_b,
            None,
            &mut backing,
        )
        .unwrap();

    let r_s1_a = GuestRange::new(0x1000_0000, 4096);
    let e_s1_a = backing.alloc_extent(AddressSpaceId(1), r_s1_a, vec![4; 4096], false);
    pinned
        .pin_range(
            gpu0.broker_fd,
            AddressSpaceId(1),
            r_s1_a,
            e_s1_a,
            None,
            &mut backing,
        )
        .unwrap();

    let exported = export_pinned_migration_ranges(&pinned).unwrap();
    assert_eq!(
        exported,
        vec![
            PinnedMigrationRange::new(1, 0x1000_0000, 12288).unwrap(), // coalesced 4K + 8K
            PinnedMigrationRange::new(1, 0x2000_4000, 4096).unwrap(),
            PinnedMigrationRange::new(2, 0x5000_0000, 8192).unwrap(),
        ]
    );
    assert_eq!(exported[0].space_id(), 1);
    assert_eq!(exported[0].guest_start(), 0x1000_0000);
    assert_eq!(exported[0].len_bytes(), 12288);
    assert_eq!(exported[0].end_exclusive(), 0x1000_3000);
    assert_eq!(total_pinned_migration_bytes(&exported).unwrap(), 24576);

    // Also verify overlapping coalescing directly via coalesce_pinned_migration_ranges.
    let overlapping = vec![
        PinnedMigrationRange::new(3, 0x1000_2000, 0x3000).unwrap(),
        PinnedMigrationRange::new(3, 0x1000_0000, 0x3000).unwrap(),
        PinnedMigrationRange::new(3, 0x1000_1000, 0x1000).unwrap(), // fully contained
        PinnedMigrationRange::new(3, 0x1000_5000, 0x1000).unwrap(), // adjacent to merged end
    ];
    let merged = coalesce_pinned_migration_ranges(&overlapping).unwrap();
    assert_eq!(
        merged,
        vec![PinnedMigrationRange::new(3, 0x1000_0000, 0x6000).unwrap()]
    );
    assert_eq!(total_pinned_migration_bytes(&merged).unwrap(), 0x6000);

    // Verify full "RVGM" wire roundtrip preserves canonical pinned ranges.
    let mut ctrl = MockSandboxProcessControl::new(8 * MIB, 2 * MIB);
    ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    let mut driver = MockCudaCheckpointDriver::new(true);
    driver.register_process(100, GpuUuid([0x11; 16]), vec![0x99; MIB as usize], None);

    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
    let image = orch
        .take_snapshot(&src_proxy, &pinned, &backing, &mut ctrl, &mut driver, None)
        .unwrap();
    let payload = GpuMigrationPayload {
        move_id: 55,
        placement_epoch: 4,
        source_worker_id: 9,
        source_vram_mib: 80 * 1024,
        pinned_ranges: exported.clone(),
        snapshot_image: image,
    };
    let encoded = payload.encode().unwrap();
    let decoded = GpuMigrationPayload::decode(&encoded).unwrap();
    assert_eq!(decoded, payload);
    assert_eq!(decoded.pinned_ranges, exported);
}

// ---------------------------------------------------------------------------
// 7. Anti-Tamper "RVGM" Wire Codec Tests
// ---------------------------------------------------------------------------

fn sample_valid_payload_bytes() -> (GpuMigrationPayload, Vec<u8>) {
    let src_gpu = h100_gpu(0, 0x100, 0x11);
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    seed_checkpointable_vram(&src_proxy, 0xC100, 0, 4096);

    let backing = InMemoryExtentBacking::new();
    let pinned = PinnedExtentTracker::new();
    let mut ctrl = MockSandboxProcessControl::new(8 * MIB, MIB);
    ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    let mut driver = MockCudaCheckpointDriver::new(true);
    driver.register_process(100, GpuUuid([0x11; 16]), vec![0xAA; 4096], None);

    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
    let image = orch
        .take_snapshot(&src_proxy, &pinned, &backing, &mut ctrl, &mut driver, None)
        .unwrap();

    let payload = GpuMigrationPayload {
        move_id: 100,
        placement_epoch: 2,
        source_worker_id: 7,
        source_vram_mib: 80 * 1024,
        pinned_ranges: vec![
            PinnedMigrationRange::new(1, 0x1000, MIGRATION_PAGE_SIZE).unwrap(),
            PinnedMigrationRange::new(1, 0x3000, MIGRATION_PAGE_SIZE).unwrap(),
        ],
        snapshot_image: image,
    };
    let bytes = payload.encode().unwrap();
    (payload, bytes)
}

#[test]
fn wire_codec_rejects_all_tampered_and_malformed_frames() {
    let (valid_payload, valid_bytes) = sample_valid_payload_bytes();
    assert_eq!(
        GpuMigrationPayload::decode(&valid_bytes).unwrap(),
        valid_payload
    );

    // 7a. Bad magic
    let mut bad_magic = valid_bytes.clone();
    bad_magic[0..4].copy_from_slice(b"XXXX");
    assert!(matches!(
        GpuMigrationPayload::decode(&bad_magic),
        Err(GpuMigrationError::Codec(_))
    ));

    // 7b. Bad version
    let mut bad_version = valid_bytes.clone();
    bad_version[4..6].copy_from_slice(&(GPU_MIGRATION_VERSION + 1).to_le_bytes());
    assert!(matches!(
        GpuMigrationPayload::decode(&bad_version),
        Err(GpuMigrationError::Codec(_))
    ));

    // 7c. Non-zero reserved flags
    let mut bad_flags = valid_bytes.clone();
    bad_flags[6..8].copy_from_slice(&1u16.to_le_bytes());
    assert!(matches!(
        GpuMigrationPayload::decode(&bad_flags),
        Err(GpuMigrationError::Codec(_))
    ));

    // 7d. Zero move_id (on decode and encode)
    let mut zero_move_id = valid_bytes.clone();
    zero_move_id[8..16].copy_from_slice(&0u64.to_le_bytes());
    assert_eq!(
        GpuMigrationPayload::decode(&zero_move_id),
        Err(GpuMigrationError::InvalidMoveId)
    );
    let mut bad_move_struct = valid_payload.clone();
    bad_move_struct.move_id = 0;
    assert_eq!(
        bad_move_struct.encode(),
        Err(GpuMigrationError::InvalidMoveId)
    );

    // 7e. Zero source_worker_id (on decode and encode)
    let mut zero_worker_id = valid_bytes.clone();
    zero_worker_id[24..32].copy_from_slice(&0u64.to_le_bytes());
    assert_eq!(
        GpuMigrationPayload::decode(&zero_worker_id),
        Err(GpuMigrationError::InvalidSourceWorkerId)
    );
    let mut bad_worker_struct = valid_payload.clone();
    bad_worker_struct.source_worker_id = 0;
    assert_eq!(
        bad_worker_struct.encode(),
        Err(GpuMigrationError::InvalidSourceWorkerId)
    );

    // 7e-2. Zero source_vram_mib (on decode and encode)
    let mut zero_vram = valid_bytes.clone();
    zero_vram[32..36].copy_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        GpuMigrationPayload::decode(&zero_vram),
        Err(GpuMigrationError::Codec(_))
    ));
    let mut bad_vram_struct = valid_payload.clone();
    bad_vram_struct.source_vram_mib = 0;
    assert!(matches!(
        bad_vram_struct.encode(),
        Err(GpuMigrationError::Codec(_))
    ));

    // 7f. Truncated bytes (header, pinned table, and snapshot body)
    assert!(matches!(
        GpuMigrationPayload::decode(&valid_bytes[..10]),
        Err(GpuMigrationError::Codec(_))
    ));
    assert!(matches!(
        GpuMigrationPayload::decode(&valid_bytes[..valid_bytes.len() - 1]),
        Err(GpuMigrationError::Codec(_))
    ));

    // 7g. Trailing garbage bytes
    let mut trailing = valid_bytes.clone();
    trailing.push(0xDE);
    assert!(matches!(
        GpuMigrationPayload::decode(&trailing),
        Err(GpuMigrationError::Codec(_))
    ));

    // 7h. Unsorted pinned ranges (swap the two 24-byte pinned range records at offset 40)
    let mut unsorted = valid_bytes.clone();
    let rec0 = valid_bytes[40..64].to_vec();
    let rec1 = valid_bytes[64..88].to_vec();
    unsorted[40..64].copy_from_slice(&rec1);
    unsorted[64..88].copy_from_slice(&rec0);
    assert!(matches!(
        GpuMigrationPayload::decode(&unsorted),
        Err(GpuMigrationError::PinnedRangeInvalid(_))
    ));

    // 7i. Overlapping pinned ranges (make record 0 length = 0x3000 so it overlaps 0x3000)
    let mut overlapping = valid_bytes.clone();
    overlapping[56..64].copy_from_slice(&0x3000u64.to_le_bytes());
    assert!(matches!(
        GpuMigrationPayload::decode(&overlapping),
        Err(GpuMigrationError::PinnedRangeInvalid(_))
    ));

    // 7i-2. Adjacent uncoalesced pinned ranges ([0x1000, 0x2000) + [0x2000, 0x3000)) rejected on decode & encode
    let mut adjacent = valid_bytes.clone();
    adjacent[56..64].copy_from_slice(&0x2000u64.to_le_bytes()); // rec0 = [0x1000, 0x3000), rec1 = [0x3000, 0x4000)
    assert!(matches!(
        GpuMigrationPayload::decode(&adjacent),
        Err(GpuMigrationError::PinnedRangeInvalid(_))
    ));
    let mut uncoalesced_struct = valid_payload.clone();
    uncoalesced_struct.pinned_ranges = vec![
        PinnedMigrationRange::new(1, 0x1000, MIGRATION_PAGE_SIZE).unwrap(),
        PinnedMigrationRange::new(1, 0x2000, MIGRATION_PAGE_SIZE).unwrap(),
    ];
    assert!(matches!(
        uncoalesced_struct.encode(),
        Err(GpuMigrationError::PinnedRangeInvalid(_))
    ));

    // 7j. Unaligned pinned range start (0x1001)
    let mut unaligned = valid_bytes.clone();
    unaligned[48..56].copy_from_slice(&0x1001u64.to_le_bytes());
    assert!(matches!(
        GpuMigrationPayload::decode(&unaligned),
        Err(GpuMigrationError::PinnedRangeInvalid(_))
    ));

    // 7k. Pinned count exceeding MAX_PINNED_MIGRATION_RANGES (offset 36..40)
    let mut too_many_pins = valid_bytes.clone();
    too_many_pins[36..40]
        .copy_from_slice(&((MAX_PINNED_MIGRATION_RANGES as u32) + 1).to_le_bytes());
    assert!(matches!(
        GpuMigrationPayload::decode(&too_many_pins),
        Err(GpuMigrationError::PinnedRangeInvalid(_))
    ));

    // 7l. Oversized snapshot_len (at offset 40 + 2 * 24 = 88)
    let mut oversized_snap = valid_bytes.clone();
    oversized_snap[88..92].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        GpuMigrationPayload::decode(&oversized_snap),
        Err(GpuMigrationError::Codec(_))
    ));

    // 7m. Constructor & range validation edge cases
    assert!(matches!(
        PinnedMigrationRange::new(1, 0x1000, 0),
        Err(GpuMigrationError::PinnedRangeInvalid(_))
    ));
    assert!(matches!(
        PinnedMigrationRange::new(1, 0x1001, 4096),
        Err(GpuMigrationError::PinnedRangeInvalid(_))
    ));
    assert!(matches!(
        PinnedMigrationRange::new(1, 0x1000, 4097),
        Err(GpuMigrationError::PinnedRangeInvalid(_))
    ));
    assert!(matches!(
        PinnedMigrationRange::new(1, u64::MAX - 4095, 8192),
        Err(GpuMigrationError::PinnedRangeInvalid(_))
    ));
    assert_eq!(
        GpuMigrationSource::new(
            0,
            1,
            1,
            GpuSnapshotOrchestrator::new(SnapshotConfig::default())
        )
        .err(),
        Some(GpuMigrationError::InvalidMoveId)
    );
    assert_eq!(
        GpuMigrationSource::new(
            1,
            1,
            0,
            GpuSnapshotOrchestrator::new(SnapshotConfig::default())
        )
        .err(),
        Some(GpuMigrationError::InvalidSourceWorkerId)
    );
    assert_eq!(
        GpuMigrationTarget::new(
            0,
            1,
            GpuSnapshotOrchestrator::new(SnapshotConfig::default())
        )
        .err(),
        Some(GpuMigrationError::InvalidMoveId)
    );
}

// ---------------------------------------------------------------------------
// 8. Review Regression Tests: VRAM Verification, Target Proxy Binding & Fence,
//    and Non-Wedged Pinned-Range Export Failure
// ---------------------------------------------------------------------------

#[test]
fn target_vram_mismatch_rejected_by_planner_and_verify_payload() {
    let src_gpu = h100_gpu(0, 0x100, 0x11);
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    seed_checkpointable_vram(&src_proxy, 0xC100, 0, MIB);

    let src_hw = GpuHardwareSpec::from_assigned(src_proxy.assigned_gpus()).unwrap();
    let src_mib = gpu_class_for_assigned(&src_proxy.assigned_gpus()[0]).memory_mib;

    // Smaller-VRAM (40 GiB) H100 target card with identical PCI IDs, model, and driver.
    let mut half_vram_gpu = h100_gpu(2, 0x300, 0x99);
    half_vram_gpu.total_vram_bytes = 40 * 1024 * MIB;
    let half_vram_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![half_vram_gpu.clone()]),
        vec![half_vram_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let half_assigned = half_vram_proxy.assigned_gpus()[0].clone();

    // 8a. Planner rejects smaller target GPU VRAM even when target_gpu_class is None.
    assert!(matches!(
        plan_gpu_migration_target(
            &src_hw,
            Some(src_mib),
            &GpuTargetCapabilities {
                target_supports_gpu: true,
                target_gpus: vec![half_assigned.clone()],
                target_gpu_class: None,
            }
        ),
        Err(GpuMigrationError::HardwareMismatch { .. })
    ));

    // 8b. Planner rejects target GPU whose VRAM disagrees with target_gpu_class.memory_mib
    //     even when source_vram_mib is None.
    let full_class = gpu_class_for_assigned(&src_proxy.assigned_gpus()[0]);
    assert!(matches!(
        plan_gpu_migration_target(
            &src_hw,
            None,
            &GpuTargetCapabilities {
                target_supports_gpu: true,
                target_gpus: vec![half_assigned.clone()],
                target_gpu_class: Some(full_class.clone()),
            }
        ),
        Err(GpuMigrationError::HardwareMismatch { .. })
    ));

    // 8c. End-to-end target verify_payload enforces payload.source_vram_mib against
    //     both target_gpus (with target_gpu_class = None) and target_gpu_class.
    let backing = InMemoryExtentBacking::new();
    let pinned = PinnedExtentTracker::new();
    let mut src_ctrl = MockSandboxProcessControl::new(8 * MIB, 2 * MIB);
    src_ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(100, GpuUuid([0x11; 16]), vec![0x77; MIB as usize], None);

    let full_dst_gpu = h100_gpu(3, 0x400, 0x88);
    let full_dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![full_dst_gpu.clone()]),
        vec![full_dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let full_target_caps = make_target_caps(full_dst_proxy.assigned_gpus(), true);

    let mut source = GpuMigrationSource::new(
        601,
        1,
        10,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    source
        .prepare(&src_proxy, &pinned, &full_target_caps)
        .unwrap();
    let payload = source
        .checkpoint_and_freeze(
            &src_proxy,
            &pinned,
            &backing,
            &mut src_ctrl,
            &mut src_driver,
            None,
        )
        .unwrap();
    assert_eq!(payload.source_vram_mib, src_mib);
    let wire = payload.encode().unwrap();

    // Target with half-VRAM GPU and target_gpu_class: None -> refused.
    let mut target_no_class = GpuMigrationTarget::new(
        601,
        1,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    assert!(matches!(
        target_no_class.verify_payload(
            &wire,
            &GpuTargetCapabilities {
                target_supports_gpu: true,
                target_gpus: vec![half_assigned],
                target_gpu_class: None,
            }
        ),
        Err(GpuMigrationError::HardwareMismatch { .. })
    ));
    assert_eq!(target_no_class.phase(), GpuTargetPhase::Idle);

    // Target with full-VRAM GPU but half-VRAM GpuClass -> refused.
    let mut target_bad_class = GpuMigrationTarget::new(
        601,
        1,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    assert!(matches!(
        target_bad_class.verify_payload(
            &wire,
            &GpuTargetCapabilities {
                target_supports_gpu: true,
                target_gpus: full_dst_proxy.assigned_gpus().to_vec(),
                target_gpu_class: Some(GpuClass {
                    memory_mib: src_mib / 2,
                    ..full_class
                }),
            }
        ),
        Err(GpuMigrationError::HardwareMismatch { .. })
    ));
    assert_eq!(target_bad_class.phase(), GpuTargetPhase::Idle);
}

#[test]
fn restore_and_activate_rejects_divergent_proxy_aliased_host_uuid_and_fenced_proxy() {
    let vram_size = MIB;
    let base_limit = 8 * MIB;
    let base_usage = 2 * MIB;

    // Prepare a 1-GPU migration payload.
    let src_gpu = h100_gpu(0, 0x100, 0x11);
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    seed_checkpointable_vram(&src_proxy, 0xC100, 0, vram_size);

    let backing = InMemoryExtentBacking::new();
    let pinned = PinnedExtentTracker::new();
    let mut src_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    src_ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(
        100,
        GpuUuid([0x11; 16]),
        vec![0x55; vram_size as usize],
        None,
    );

    let verified_dst_gpu = h100_gpu(2, 0x300, 0x88);
    let verified_dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![verified_dst_gpu.clone()]),
        vec![verified_dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let verified_caps = make_target_caps(verified_dst_proxy.assigned_gpus(), true);

    let mut source = GpuMigrationSource::new(
        701,
        2,
        10,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    source.prepare(&src_proxy, &pinned, &verified_caps).unwrap();
    let wire = source
        .checkpoint_and_freeze(
            &src_proxy,
            &pinned,
            &backing,
            &mut src_ctrl,
            &mut src_driver,
            None,
        )
        .unwrap()
        .encode()
        .unwrap();

    // Case A: Divergent target_proxy (different GPU UUID than what verify_payload checked).
    let wrong_dst_gpu = h100_gpu(4, 0x500, 0x99);
    let wrong_dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![wrong_dst_gpu.clone()]),
        vec![wrong_dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let mut target = GpuMigrationTarget::new(
        701,
        2,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    target.verify_payload(&wire, &verified_caps).unwrap();
    let mut dst_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    let mut dst_driver = MockCudaCheckpointDriver::new(true);
    assert!(matches!(
        target.restore_and_activate(&wrong_dst_proxy, &mut dst_ctrl, &mut dst_driver, None),
        Err(GpuMigrationError::HardwareMismatch { .. })
    ));
    assert_eq!(target.phase(), GpuTargetPhase::Aborted);
    assert_eq!(dst_driver.process_state(100), None);

    // Case B: Lease-fenced target_proxy -> rejected immediately with Fenced.
    let fenced_dst_gpu = h100_gpu(2, 0x300, 0x88);
    let fenced_dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![fenced_dst_gpu.clone()]),
        vec![fenced_dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    fenced_dst_proxy.trigger_lease_fence();
    let mut target_fenced = GpuMigrationTarget::new(
        701,
        2,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    target_fenced.verify_payload(&wire, &verified_caps).unwrap();
    let mut dst_ctrl2 = MockSandboxProcessControl::new(base_limit, base_usage);
    let mut dst_driver2 = MockCudaCheckpointDriver::new(true);
    assert_eq!(
        target_fenced.restore_and_activate(
            &fenced_dst_proxy,
            &mut dst_ctrl2,
            &mut dst_driver2,
            None
        ),
        Err(GpuMigrationError::Fenced)
    );
    assert_eq!(target_fenced.phase(), GpuTargetPhase::Aborted);
    assert_eq!(dst_driver2.process_state(100), None);

    // Case C: 2-GPU restore onto a target_proxy with aliased physical host_uuids
    //         (distinct guest_uuids, same host_uuid) -> rejected with HardwareMismatch.
    let src2_gpu0 = h100_gpu(0, 0x100, 0x21);
    let src2_gpu1 = h100_gpu(1, 0x101, 0x22);
    let src2_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src2_gpu0.clone(), src2_gpu1.clone()]),
        vec![src2_gpu0, src2_gpu1],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl2 = src2_proxy.open_ctl(0).unwrap();
    let g2_0 = src2_proxy.open_gpu(0, 0).unwrap();
    let g2_1 = src2_proxy.open_gpu(0, 1).unwrap();
    seed_checkpointable_vram(&src2_proxy, 0xC100, 0, vram_size);
    seed_checkpointable_vram(&src2_proxy, 0xC200, 1, vram_size);

    let mut src2_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    src2_ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl2.guest_fd, g2_0.guest_fd, g2_1.guest_fd],
    });
    let mut src2_driver = MockCudaCheckpointDriver::new(true);
    src2_driver.register_process(
        100,
        GpuUuid([0x21; 16]),
        vec![0x66; vram_size as usize],
        None,
    );

    let valid_dst2_gpu0 = h100_gpu(2, 0x300, 0xA1);
    let valid_dst2_gpu1 = h100_gpu(3, 0x301, 0xA2);
    let valid_dst2_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![valid_dst2_gpu0.clone(), valid_dst2_gpu1.clone()]),
        vec![valid_dst2_gpu0, valid_dst2_gpu1],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let valid_dst2_caps = make_target_caps(valid_dst2_proxy.assigned_gpus(), true);

    let mut source2 = GpuMigrationSource::new(
        702,
        1,
        10,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    source2
        .prepare(&src2_proxy, &pinned, &valid_dst2_caps)
        .unwrap();
    let wire2 = source2
        .checkpoint_and_freeze(
            &src2_proxy,
            &pinned,
            &backing,
            &mut src2_ctrl,
            &mut src2_driver,
            None,
        )
        .unwrap()
        .encode()
        .unwrap();

    let mut aliased_gpu0 = h100_gpu(2, 0x300, 0xA1);
    aliased_gpu0.guest_uuid = Some(GpuUuid([0xA1; 16]));
    let mut aliased_gpu1 = h100_gpu(3, 0x301, 0xA1); // same host_uuid as aliased_gpu0!
    aliased_gpu1.guest_uuid = Some(GpuUuid([0xA2; 16])); // matches verified visible_uuid!
    let aliased_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![aliased_gpu0.clone(), aliased_gpu1.clone()]),
        vec![aliased_gpu0, aliased_gpu1],
        CapabilityMask::DEFAULT_COMPUTE,
    );

    let mut target2 = GpuMigrationTarget::new(
        702,
        1,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    target2.verify_payload(&wire2, &valid_dst2_caps).unwrap();
    let mut dst2_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    let mut dst2_driver = MockCudaCheckpointDriver::new(true);
    assert!(matches!(
        target2.restore_and_activate(&aliased_proxy, &mut dst2_ctrl, &mut dst2_driver, None),
        Err(GpuMigrationError::HardwareMismatch { .. })
    ));
    assert_eq!(target2.phase(), GpuTargetPhase::Aborted);
    assert_eq!(dst2_driver.process_state(100), None);
}

#[test]
fn pinned_range_cap_and_checkpoint_failure_leave_source_unwedged() {
    // 8d. Coalescer enforces MAX_PINNED_MIGRATION_RANGES cleanly in O(N log N).
    let oversized: Vec<PinnedMigrationRange> = (0..=(MAX_PINNED_MIGRATION_RANGES as u64))
        .map(|i| {
            PinnedMigrationRange::new(
                1,
                0x1000_0000 + i * (2 * MIGRATION_PAGE_SIZE),
                MIGRATION_PAGE_SIZE,
            )
            .unwrap()
        })
        .collect();
    assert!(matches!(
        coalesce_pinned_migration_ranges(&oversized),
        Err(GpuMigrationError::PinnedRangeInvalid(_))
    ));

    // 8e. Mid-checkpoint driver failure leaves source unwedged in Prepared (gate open,
    //     zero headroom, world running) and allows clean abort_and_resume_source.
    let vram_size = MIB;
    let base_limit = 8 * MIB;
    let base_usage = 2 * MIB;

    let src_gpu = h100_gpu(0, 0x100, 0x11);
    let src_uuid = src_gpu.uuid;
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    seed_checkpointable_vram(&src_proxy, 0xC100, 0, vram_size);

    let backing = InMemoryExtentBacking::new();
    let pinned = PinnedExtentTracker::new();
    let mut src_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    src_ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(100, src_uuid, vec![0x88; vram_size as usize], None);
    src_driver.fail_lock_timeout_tgid = Some(100);

    let dst_gpu = h100_gpu(2, 0x300, 0x88);
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = make_target_caps(dst_proxy.assigned_gpus(), true);

    let mut source = GpuMigrationSource::new(
        801,
        1,
        10,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    source.prepare(&src_proxy, &pinned, &target_caps).unwrap();
    assert_eq!(source.phase(), GpuMigrationPhase::Prepared);

    let err = source
        .checkpoint_and_freeze(
            &src_proxy,
            &pinned,
            &backing,
            &mut src_ctrl,
            &mut src_driver,
            None,
        )
        .unwrap_err();
    assert!(matches!(err, GpuMigrationError::Snapshot(_)));
    assert_eq!(source.phase(), GpuMigrationPhase::Prepared);
    assert!(!src_ctrl.is_world_stopped());
    assert_eq!(src_proxy.gate().state(), GateState::Open);
    assert_eq!(src_ctrl.memory_headroom_bytes(), 0);
    assert_eq!(
        src_driver.process_state(100),
        Some(MockCudaProcessState::Running)
    );
    assert_eq!(
        source
            .abort_and_resume_source(&src_proxy, &mut src_ctrl, &mut src_driver, None)
            .unwrap(),
        None
    );
    assert_eq!(source.phase(), GpuMigrationPhase::Aborted);
}

#[test]
fn failed_migration_rollback_and_target_restore_keep_proxy_gate_closed() {
    let vram_size = MIB;
    let base_limit = 8 * MIB;
    let base_usage = 2 * MIB;

    let src_gpu = h100_gpu(0, 0x100, 0x41);
    let src_uuid = src_gpu.uuid;
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    seed_checkpointable_vram(&src_proxy, 0xC410, 0, vram_size);

    let backing = InMemoryExtentBacking::new();
    let pinned = PinnedExtentTracker::new();
    let mut src_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    src_ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(100, src_uuid, vec![0x77; vram_size as usize], Some(102));

    let dst_gpu = h100_gpu(2, 0x300, 0x89);
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = make_target_caps(dst_proxy.assigned_gpus(), true);

    let mut source = GpuMigrationSource::new(
        802,
        1,
        10,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    source.prepare(&src_proxy, &pinned, &target_caps).unwrap();
    let payload = source
        .checkpoint_and_freeze(
            &src_proxy,
            &pinned,
            &backing,
            &mut src_ctrl,
            &mut src_driver,
            None,
        )
        .unwrap();
    let wire = payload.encode().unwrap();

    // Target restore failure keeps target proxy gate Armed and never resumes tasks.
    let mut target = GpuMigrationTarget::new(
        802,
        1,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    target.verify_payload(&wire, &target_caps).unwrap();
    let mut dst_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    let mut dst_driver = MockCudaCheckpointDriver::new(true);
    dst_driver.inject_fault_during_restore = Some(DeviceMappingFault {
        tgid: 100,
        tid: 102,
        fault_addr: 0x3000,
    });
    let target_err = target
        .restore_and_activate(&dst_proxy, &mut dst_ctrl, &mut dst_driver, None)
        .unwrap_err();
    assert!(matches!(target_err, GpuMigrationError::Snapshot(_)));
    assert_eq!(target.phase(), GpuTargetPhase::Aborted);
    assert_eq!(dst_proxy.gate().state(), GateState::Armed);
    assert_eq!(dst_ctrl.resume_all_count, 0);
    assert_eq!(dst_ctrl.memory_headroom_bytes(), 0);

    // Source rollback failure keeps source proxy gate Armed and world stopped.
    src_driver.inject_fault_during_restore = Some(DeviceMappingFault {
        tgid: 100,
        tid: 102,
        fault_addr: 0x4000,
    });
    let rollback_err = source
        .abort_and_resume_source(&src_proxy, &mut src_ctrl, &mut src_driver, None)
        .unwrap_err();
    assert!(matches!(rollback_err, GpuMigrationError::Snapshot(_)));
    assert_eq!(source.phase(), GpuMigrationPhase::Aborted);
    assert!(src_ctrl.is_world_stopped());
    assert_eq!(src_proxy.gate().state(), GateState::Armed);
    assert_eq!(src_ctrl.memory_headroom_bytes(), 0);
}
