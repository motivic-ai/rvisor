#![forbid(unsafe_code)]

//! End-to-end integration tests for the `rvisor-warden` M11 L8 GPU live
//! migration bridge (`rvisor_warden::gpu_migration`, GPU Roadmap Step 14).

use std::error::Error as _;

use rvisor_blob::MemoryStore;
use rvisor_kernel_core::GuestRange;
use rvisor_protocol::{JobId, LeaderTerm, LeaseTerm, PlacementEpoch};
use rvisor_warden::gpu_migration::{
    GpuMigrationBridgeError, GpuPinnedDirtySource, WardenGpuCaptureParams, WardenGpuRestoreParams,
    capture_gpu_migration_bundle, enforce_authority_lease_fence, enforce_migration_lease_fence,
    export_pinned_guest_ranges, guest_page_range_to_pinned_range, pinned_range_to_guest_page_range,
    validate_gpu_migration_bundle_consistency, verify_and_restore_gpu_migration,
};
use rvisor_warden_gpu::migration::{
    GpuMigrationError, GpuMigrationPhase, GpuMigrationSource, GpuMigrationTarget,
    GpuTargetCapabilities, GpuTargetPhase, gpu_class_for_assigned,
};
use rvisor_warden_gpu::nvidia::{
    AssignedGpu, GateState, GpuUuid, HostGpuConfig, MockNvidiaBroker, NvidiaProxy,
};
use rvisor_warden_gpu::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use rvisor_warden_gpu::passthrough::CapabilityMask;
use rvisor_warden_gpu::pinned::{AddressSpaceId, InMemoryExtentBacking, PinnedExtentTracker};
use rvisor_warden_gpu::scrub::{
    GpuScrubManager, GpuSlotKey, MemoryCleanMarkStore, MockGpuHealthChecker, MockGpuScrubber,
};
use rvisor_warden_gpu::snapshot::{
    CheckpointStorageMode, DeviceMappingFault, GpuSnapshotOrchestrator, MockCudaCheckpointDriver,
    MockCudaProcessState, MockSandboxProcessControl, SandboxProcessControl, SnapshotConfig,
    TaskInfo,
};
use rvisor_warden_snapshot::SnapshotError;
use rvisor_warden_snapshot::migration::{
    DirtySource, GuestPageRange, MigrationFenceAuthority, MigrationLeaseFence, PeerRangeDescriptor,
    PeerResidueTracker, PreCopyPolicy, PreCopySession, ReleasedPeer, TransientMigrationManifest,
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

fn make_target_caps(gpus: &[AssignedGpu]) -> GpuTargetCapabilities {
    GpuTargetCapabilities {
        target_supports_gpu: true,
        target_gpus: gpus.to_vec(),
        target_gpu_class: gpus.first().map(gpu_class_for_assigned),
    }
}

fn deterministic_weights(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i.wrapping_mul(37).wrapping_add(seed as usize)) & 0xFF) as u8)
        .collect()
}

struct MockDirtySource {
    dirty_ranges: Vec<GuestPageRange>,
    cpu_pinned: Vec<GuestPageRange>,
    fail_take: bool,
}

impl DirtySource for MockDirtySource {
    fn take_dirty_ranges(&mut self) -> Result<Vec<GuestPageRange>, SnapshotError> {
        if self.fail_take {
            return Err(SnapshotError::InvalidManifest(
                "injected dirty-log read failure".into(),
            ));
        }
        Ok(std::mem::take(&mut self.dirty_ranges))
    }

    fn pinned_ranges(&self) -> Vec<GuestPageRange> {
        self.cpu_pinned.clone()
    }
}

// ---------------------------------------------------------------------------
// 1. End-to-End GPU Live Migration + L3 Pre-Copy Residue + Peer Drain + Scrub
// ---------------------------------------------------------------------------

#[test]
fn end_to_end_gpu_live_migration_with_precopy_pinned_residue_and_peer_drain() {
    let vram_size = 2 * MIB;
    let base_limit = 8 * MIB;
    let base_usage = 4 * MIB;
    let job_id = JobId::new(1, 500);
    let move_id = 42;
    let placement_epoch = 3;
    let source_worker_id = 1001;
    let move_token = [0xAB; 32];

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

    // Pin two DMA guest extents across two address spaces (CPU dirty log has ZERO dirty pages!).
    let mut backing = InMemoryExtentBacking::new();
    let mut pinned = PinnedExtentTracker::new();
    let dma_a = GuestRange::new(0x1000_0000, 8192);
    let ext_a = backing.alloc_extent(AddressSpaceId(1), dma_a, vec![0xAA; 8192], false);
    pinned
        .pin_range(
            gpu0.broker_fd,
            AddressSpaceId(1),
            dma_a,
            ext_a,
            None,
            &mut backing,
        )
        .unwrap();
    let dma_b = GuestRange::new(0x3000_0000, 4096);
    let ext_b = backing.alloc_extent(AddressSpaceId(2), dma_b, vec![0xBB; 4096], false);
    pinned
        .pin_range(
            gpu0.broker_fd,
            AddressSpaceId(2),
            dma_b,
            ext_b,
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
    let weights = deterministic_weights(vram_size as usize, 9);
    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(100, src_uuid, weights.clone(), Some(102));

    let dst_gpu = h100_gpu(3, 0x400, 0x99);
    let dst_uuid = dst_gpu.uuid;
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = make_target_caps(dst_proxy.assigned_gpus());

    let mut source = GpuMigrationSource::new(
        move_id,
        placement_epoch,
        source_worker_id,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    source.prepare(&src_proxy, &pinned, &target_caps).unwrap();

    let precopy = PreCopySession::new(PreCopyPolicy::default_voluntary());
    let mut dirty = MockDirtySource {
        // CPU dirty log is empty; GPU driver-pinned extents MUST still land in final residue!
        dirty_ranges: vec![GuestPageRange::new(1, 0x2000_0000, 4096).unwrap()],
        cpu_pinned: vec![],
        fail_take: false,
    };
    let capture_params = WardenGpuCaptureParams {
        job_id,
        base_manifest_id: None,
        move_token,
        source_generation: 1,
        fence: MigrationLeaseFence::new(LeaseTerm(1), LeaderTerm(1), 10_000),
        now_ns: 1_000,
        custom_store: None,
        custom_sink_helper_overhead_bytes: 0,
    };

    let bundle = capture_gpu_migration_bundle(
        &mut source,
        &capture_params,
        &precopy,
        &mut dirty,
        &src_proxy,
        &pinned,
        &backing,
        &mut src_ctrl,
        &mut src_driver,
    )
    .unwrap();
    assert_eq!(source.phase(), GpuMigrationPhase::FrozenCheckpointed);
    assert_eq!(bundle.manifest.pinned_ranges.len(), 2);
    assert_eq!(bundle.manifest.peer_ranges.len(), 3); // 2 GPU pinned + 1 CPU dirty

    // Target verify, restore & register peer residue.
    let mut target = GpuMigrationTarget::new(
        move_id,
        placement_epoch,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    let residue_tracker = PeerResidueTracker::new();
    let mut dst_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    let mut dst_driver = MockCudaCheckpointDriver::new(true);
    let restore_params = WardenGpuRestoreParams {
        expected_job_id: job_id,
        target_caps: &target_caps,
        custom_store: None,
        custom_sink_helper_overhead_bytes: 0,
    };

    let outcome = verify_and_restore_gpu_migration(
        &mut target,
        &restore_params,
        &bundle.manifest_bytes,
        &bundle.gpu_payload_bytes,
        &residue_tracker,
        &dst_proxy,
        &mut dst_ctrl,
        &mut dst_driver,
    )
    .unwrap();
    assert_eq!(target.phase(), GpuTargetPhase::Restored);
    assert_eq!(outcome.remapping.map_uuid(src_uuid), Some(dst_uuid));
    assert_eq!(dst_driver.process_gpu_uuid(100), Some(dst_uuid));
    assert_eq!(dst_driver.process_vram(100), Some(weights.as_slice()));
    assert_eq!(dst_proxy.gate().state(), GateState::Open);
    assert_eq!(dst_ctrl.memory_headroom_bytes(), 0);

    // PeerResidueTracker must hold all 16 KiB (8 KiB DMA + 4 KiB CPU dirty + 4 KiB DMA).
    assert_eq!(residue_tracker.pending_residue_bytes(), 16_384);
    assert!(!residue_tracker.can_start_voluntary_op());

    // Drain every peer range -> releases source worker peer cleanly.
    assert!(
        residue_tracker
            .mark_pulled(1, 0x1000_0000, 8192)
            .unwrap()
            .is_empty()
    );
    assert!(
        residue_tracker
            .mark_pulled(1, 0x2000_0000, 4096)
            .unwrap()
            .is_empty()
    );
    let released = residue_tracker.mark_pulled(2, 0x3000_0000, 4096).unwrap();
    assert_eq!(
        released,
        vec![ReleasedPeer {
            move_id,
            source_worker_id,
        }]
    );
    assert_eq!(residue_tracker.pending_residue_bytes(), 0);
    assert!(residue_tracker.can_start_voluntary_op());

    // Source commits and hands released slot to GpuScrubManager.
    let commit = source.commit_and_release_source(&src_proxy).unwrap();
    let expected_slot = GpuSlotKey::whole_gpu(0, src_uuid);
    assert_eq!(commit.released_slots, vec![expected_slot]);
    let mut scrub =
        GpuScrubManager::new(vec![expected_slot], "boot-1", MemoryCleanMarkStore::new());
    let mut scrubber = MockGpuScrubber::new();
    let mut checker = MockGpuHealthChecker::new();
    scrub
        .scrub_and_health_check(&expected_slot, &mut scrubber, &mut checker)
        .unwrap();
    scrub.assign(&expected_slot, job_id).unwrap();
    scrub.release_on_exit(&expected_slot, job_id).unwrap();
    assert!(scrub.state(&expected_slot).unwrap().is_dirty());
}

// ---------------------------------------------------------------------------
// 2. CustomStorage Mode Live Migration via BlobStoreCustomStorageSink
// ---------------------------------------------------------------------------

#[test]
fn custom_storage_live_migration_via_blob_store_sink() {
    let vram_size = 2 * MIB;
    let base_limit = 6 * MIB;
    let base_usage = 5 * MIB;
    let job_id = JobId::new(2, 600);
    let move_id = 77;
    let placement_epoch = 5;

    let src_gpu = h100_gpu(0, 0x100, 0x31);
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
    let weights = deterministic_weights(vram_size as usize, 0x5C);
    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(100, src_uuid, weights.clone(), Some(102));

    let dst_gpu = h100_gpu(2, 0x300, 0x81);
    let dst_uuid = dst_gpu.uuid;
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = make_target_caps(dst_proxy.assigned_gpus());

    let store = MemoryStore::new();
    let cfg = SnapshotConfig {
        storage_mode: CheckpointStorageMode::CustomStorage,
        ..SnapshotConfig::default()
    };

    let mut source = GpuMigrationSource::new(
        move_id,
        placement_epoch,
        2002,
        GpuSnapshotOrchestrator::new(cfg.clone()),
    )
    .unwrap();
    source.prepare(&src_proxy, &pinned, &target_caps).unwrap();

    let precopy = PreCopySession::new(PreCopyPolicy::default_voluntary());
    let mut dirty = MockDirtySource {
        dirty_ranges: vec![],
        cpu_pinned: vec![],
        fail_take: false,
    };
    let capture_params = WardenGpuCaptureParams {
        job_id,
        base_manifest_id: None,
        move_token: [0xCD; 32],
        source_generation: 1,
        fence: MigrationLeaseFence::new(LeaseTerm(1), LeaderTerm(1), 50_000),
        now_ns: 1_000,
        custom_store: Some(&store),
        custom_sink_helper_overhead_bytes: 0,
    };

    let bundle = capture_gpu_migration_bundle(
        &mut source,
        &capture_params,
        &precopy,
        &mut dirty,
        &src_proxy,
        &pinned,
        &backing,
        &mut src_ctrl,
        &mut src_driver,
    )
    .unwrap();
    assert_eq!(
        bundle.gpu_payload.snapshot_image.state.storage_mode,
        CheckpointStorageMode::CustomStorage
    );
    assert_eq!(bundle.gpu_payload.snapshot_image.state.headroom_bytes, 0);
    assert!(
        !bundle
            .gpu_payload
            .snapshot_image
            .custom_storage_extents
            .is_empty()
    );

    // Refusing restore when custom_store is missing leaves target Idle & driver untouched.
    let mut target_no_store = GpuMigrationTarget::new(
        move_id,
        placement_epoch,
        GpuSnapshotOrchestrator::new(cfg.clone()),
    )
    .unwrap();
    let residue_no_store = PeerResidueTracker::new();
    let mut dst_ctrl_no_store = MockSandboxProcessControl::new(base_limit, base_usage);
    let mut dst_driver_no_store = MockCudaCheckpointDriver::new(true);
    let err = verify_and_restore_gpu_migration(
        &mut target_no_store,
        &WardenGpuRestoreParams {
            expected_job_id: job_id,
            target_caps: &target_caps,
            custom_store: None,
            custom_sink_helper_overhead_bytes: 0,
        },
        &bundle.manifest_bytes,
        &bundle.gpu_payload_bytes,
        &residue_no_store,
        &dst_proxy,
        &mut dst_ctrl_no_store,
        &mut dst_driver_no_store,
    )
    .unwrap_err();
    assert!(matches!(err, GpuMigrationBridgeError::ManifestMismatch(_)));
    assert_eq!(target_no_store.phase(), GpuTargetPhase::Idle);
    assert_eq!(dst_driver_no_store.process_state(100), None);

    // Restoring with the shared BlobStore succeeds bit-exact with UUID remap!
    let mut target =
        GpuMigrationTarget::new(move_id, placement_epoch, GpuSnapshotOrchestrator::new(cfg))
            .unwrap();
    let residue = PeerResidueTracker::new();
    let mut dst_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    let mut dst_driver = MockCudaCheckpointDriver::new(true);
    let outcome = verify_and_restore_gpu_migration(
        &mut target,
        &WardenGpuRestoreParams {
            expected_job_id: job_id,
            target_caps: &target_caps,
            custom_store: Some(&store),
            custom_sink_helper_overhead_bytes: 0,
        },
        &bundle.manifest_bytes,
        &bundle.gpu_payload_bytes,
        &residue,
        &dst_proxy,
        &mut dst_ctrl,
        &mut dst_driver,
    )
    .unwrap();
    assert_eq!(target.phase(), GpuTargetPhase::Restored);
    assert_eq!(outcome.remapping.map_uuid(src_uuid), Some(dst_uuid));
    assert_eq!(dst_driver.process_gpu_uuid(100), Some(dst_uuid));
    assert_eq!(dst_driver.process_vram(100), Some(weights.as_slice()));
    assert_eq!(dst_ctrl.memory_headroom_bytes(), 0);
}

// ---------------------------------------------------------------------------
// 3. GpuPinnedDirtySource Coalescing & Conversion Roundtrip
// ---------------------------------------------------------------------------

#[test]
fn gpu_pinned_dirty_source_merges_and_coalesces_with_cpu_pins_in_finalize_residue() {
    let src_gpu = h100_gpu(0, 0x100, 0x11);
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();

    let mut backing = InMemoryExtentBacking::new();
    let mut pinned = PinnedExtentTracker::new();
    let r1 = GuestRange::new(0x1000_0000, 4096);
    let e1 = backing.alloc_extent(AddressSpaceId(1), r1, vec![1; 4096], false);
    pinned
        .pin_range(
            gpu0.broker_fd,
            AddressSpaceId(1),
            r1,
            e1,
            None,
            &mut backing,
        )
        .unwrap();

    let exported = export_pinned_guest_ranges(&pinned).unwrap();
    assert_eq!(
        exported,
        vec![GuestPageRange::new(1, 0x1000_0000, 4096).unwrap()]
    );
    let roundtrip =
        pinned_range_to_guest_page_range(guest_page_range_to_pinned_range(exported[0]).unwrap())
            .unwrap();
    assert_eq!(roundtrip, exported[0]);

    let mut inner = MockDirtySource {
        dirty_ranges: vec![],
        // Adjacent to GPU pin [0x1000_0000, 0x1000_1000) -> should coalesce into 8 KiB!
        cpu_pinned: vec![GuestPageRange::new(1, 0x1000_1000, 4096).unwrap()],
        fail_take: false,
    };
    let mut adapter = GpuPinnedDirtySource::new(&mut inner, &pinned).unwrap();
    assert_eq!(adapter.gpu_pinned_ranges().len(), 1);

    // Add a second GPU pin in space 2 and refresh adapter before finalizing residue.
    let r2 = GuestRange::new(0x4000_0000, 8192);
    let e2 = backing.alloc_extent(AddressSpaceId(2), r2, vec![2; 8192], false);
    pinned
        .pin_range(
            gpu0.broker_fd,
            AddressSpaceId(2),
            r2,
            e2,
            None,
            &mut backing,
        )
        .unwrap();
    adapter.refresh_gpu_pins(&pinned).unwrap();
    assert_eq!(adapter.gpu_pinned_ranges().len(), 2);

    let precopy = PreCopySession::new(PreCopyPolicy::default_voluntary());
    let (peer_ranges, pinned_out) = precopy
        .finalize_residue(&mut adapter, 100, 55, [0x77; 32], PlacementEpoch(2), 1)
        .unwrap();
    assert_eq!(
        pinned_out,
        vec![
            GuestPageRange::new(1, 0x1000_0000, 8192).unwrap(),
            GuestPageRange::new(2, 0x4000_0000, 8192).unwrap(),
        ]
    );
    assert_eq!(peer_ranges.len(), 2);
    assert_eq!(peer_ranges[0].guest_range(), pinned_out[0]);
    assert_eq!(peer_ranges[1].guest_range(), pinned_out[1]);
}

// ---------------------------------------------------------------------------
// 4. Lease Fence Expiry & Authority Revocation
// ---------------------------------------------------------------------------

#[test]
fn lease_fence_expiry_and_authority_revocation_fence_source_immediately() {
    let vram_size = MIB;
    let src_gpu = h100_gpu(0, 0x100, 0x11);
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    seed_checkpointable_vram(&src_proxy, 0xC100, 0, vram_size);

    let dst_gpu = h100_gpu(2, 0x300, 0x88);
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = make_target_caps(dst_proxy.assigned_gpus());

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
    driver.register_process(
        100,
        GpuUuid([0x11; 16]),
        vec![0x33; vram_size as usize],
        None,
    );

    // Case A: Expired fence passed to capture_gpu_migration_bundle fences immediately with 0 lock calls.
    let mut source = GpuMigrationSource::new(
        101,
        1,
        10,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    source.prepare(&src_proxy, &pinned, &target_caps).unwrap();
    let precopy = PreCopySession::new(PreCopyPolicy::default_voluntary());
    let mut dirty = MockDirtySource {
        dirty_ranges: vec![],
        cpu_pinned: vec![],
        fail_take: false,
    };
    let err = capture_gpu_migration_bundle(
        &mut source,
        &WardenGpuCaptureParams {
            job_id: JobId::new(1, 101),
            base_manifest_id: None,
            move_token: [0x11; 32],
            source_generation: 1,
            fence: MigrationLeaseFence::new(LeaseTerm(1), LeaderTerm(1), 5_000),
            now_ns: 5_000, // expired!
            custom_store: None,
            custom_sink_helper_overhead_bytes: 0,
        },
        &precopy,
        &mut dirty,
        &src_proxy,
        &pinned,
        &backing,
        &mut ctrl,
        &mut driver,
    )
    .unwrap_err();
    assert!(matches!(err, GpuMigrationBridgeError::LeaseFenced));
    assert_eq!(source.phase(), GpuMigrationPhase::Fenced);
    assert_eq!(driver.lock_call_count, 0);
    assert_eq!(src_proxy.gate().state(), GateState::Fenced);
    assert!(
        src_proxy
            .passthrough()
            .in_flight_tracker()
            .is_lease_fenced()
    );

    // Case B: MigrationFenceAuthority lease revocation fences immediately via enforce_authority_lease_fence.
    let src_gpu2 = h100_gpu(0, 0x100, 0x12);
    let src_proxy2 = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu2.clone()]),
        vec![src_gpu2],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    seed_checkpointable_vram(&src_proxy2, 0xC100, 0, vram_size);
    let mut source2 = GpuMigrationSource::new(
        102,
        1,
        10,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    source2.prepare(&src_proxy2, &pinned, &target_caps).unwrap();

    let authority =
        MigrationFenceAuthority::new(PlacementEpoch(1), LeaderTerm(1), LeaseTerm(1), 100_000);
    enforce_authority_lease_fence(&mut source2, &src_proxy2, &authority, 1_000).unwrap();
    authority.expire_lease();
    let err2 =
        enforce_authority_lease_fence(&mut source2, &src_proxy2, &authority, 1_001).unwrap_err();
    assert!(matches!(err2, GpuMigrationBridgeError::LeaseFenced));
    assert_eq!(source2.phase(), GpuMigrationPhase::Fenced);
    assert_eq!(src_proxy2.gate().state(), GateState::Fenced);

    // Direct helper check on already-fenced source stays fenced.
    let valid_fence = MigrationLeaseFence::new(LeaseTerm(1), LeaderTerm(1), 999_999);
    assert!(matches!(
        enforce_migration_lease_fence(&mut source2, &src_proxy2, &valid_fence, 1_002),
        Err(GpuMigrationBridgeError::LeaseFenced)
    ));
}

// ---------------------------------------------------------------------------
// 5. Post-Freeze DirtySource Failure Rolls Back Frozen Source Cleanly
// ---------------------------------------------------------------------------

#[test]
fn post_freeze_dirty_source_error_rolls_back_frozen_source_cleanly() {
    let vram_size = MIB;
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
    let mut src_ctrl = MockSandboxProcessControl::new(8 * MIB, 2 * MIB);
    src_ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    let weights = deterministic_weights(vram_size as usize, 0x44);
    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(100, src_uuid, weights.clone(), Some(102));

    let dst_gpu = h100_gpu(2, 0x300, 0x88);
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = make_target_caps(dst_proxy.assigned_gpus());

    let mut source = GpuMigrationSource::new(
        201,
        1,
        10,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    source.prepare(&src_proxy, &pinned, &target_caps).unwrap();

    let precopy = PreCopySession::new(PreCopyPolicy::default_voluntary());
    let mut failing_dirty = MockDirtySource {
        dirty_ranges: vec![],
        cpu_pinned: vec![],
        fail_take: true,
    };

    let err = capture_gpu_migration_bundle(
        &mut source,
        &WardenGpuCaptureParams {
            job_id: JobId::new(1, 201),
            base_manifest_id: None,
            move_token: [0x22; 32],
            source_generation: 1,
            fence: MigrationLeaseFence::new(LeaseTerm(1), LeaderTerm(1), 50_000),
            now_ns: 1_000,
            custom_store: None,
            custom_sink_helper_overhead_bytes: 0,
        },
        &precopy,
        &mut failing_dirty,
        &src_proxy,
        &pinned,
        &backing,
        &mut src_ctrl,
        &mut src_driver,
    )
    .unwrap_err();
    assert!(matches!(err, GpuMigrationBridgeError::Snapshot(_)));
    // Snapshot did run, then automatic abort_and_resume_source unfroze the sandbox cleanly!
    assert_eq!(src_driver.lock_call_count, 1);
    assert_eq!(source.phase(), GpuMigrationPhase::Aborted);
    assert!(!src_ctrl.is_world_stopped());
    assert_eq!(src_proxy.gate().state(), GateState::Open);
    assert_eq!(src_ctrl.memory_headroom_bytes(), 0);
    assert_eq!(
        src_driver.process_state(100),
        Some(MockCudaProcessState::Running)
    );
    assert_eq!(src_driver.process_vram(100), Some(weights.as_slice()));
}

// ---------------------------------------------------------------------------
// 6. Target Anti-Tamper Cross-Consistency & Overlap Refusal
// ---------------------------------------------------------------------------

#[test]
fn target_anti_tamper_rejects_stripped_pins_identity_mismatch_and_overlapping_residue() {
    let vram_size = MIB;
    let job_id = JobId::new(3, 300);
    let move_id = 301;
    let placement_epoch = 4;

    let src_gpu = h100_gpu(0, 0x100, 0x11);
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
    let dma = GuestRange::new(0x1000_0000, 4096);
    let ext = backing.alloc_extent(AddressSpaceId(1), dma, vec![0x99; 4096], false);
    pinned
        .pin_range(
            gpu0.broker_fd,
            AddressSpaceId(1),
            dma,
            ext,
            None,
            &mut backing,
        )
        .unwrap();

    let mut src_ctrl = MockSandboxProcessControl::new(8 * MIB, 2 * MIB);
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

    let dst_gpu = h100_gpu(2, 0x300, 0x88);
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = make_target_caps(dst_proxy.assigned_gpus());

    let mut source = GpuMigrationSource::new(
        move_id,
        placement_epoch,
        9001,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    source.prepare(&src_proxy, &pinned, &target_caps).unwrap();

    let precopy = PreCopySession::new(PreCopyPolicy::default_voluntary());
    let mut dirty = MockDirtySource {
        dirty_ranges: vec![],
        cpu_pinned: vec![],
        fail_take: false,
    };
    let bundle = capture_gpu_migration_bundle(
        &mut source,
        &WardenGpuCaptureParams {
            job_id,
            base_manifest_id: None,
            move_token: [0x33; 32],
            source_generation: 1,
            fence: MigrationLeaseFence::new(LeaseTerm(1), LeaderTerm(1), 50_000),
            now_ns: 1_000,
            custom_store: None,
            custom_sink_helper_overhead_bytes: 0,
        },
        &precopy,
        &mut dirty,
        &src_proxy,
        &pinned,
        &backing,
        &mut src_ctrl,
        &mut src_driver,
    )
    .unwrap();

    // Helper to attempt restore and assert ManifestMismatch with zero side effects.
    let assert_tampered_manifest_rejected = |bad_manifest: TransientMigrationManifest| {
        let bad_bytes = bad_manifest.encode().unwrap();
        let mut target = GpuMigrationTarget::new(
            move_id,
            placement_epoch,
            GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
        )
        .unwrap();
        let tracker = PeerResidueTracker::new();
        let mut dst_ctrl = MockSandboxProcessControl::new(8 * MIB, 2 * MIB);
        let mut dst_driver = MockCudaCheckpointDriver::new(true);
        let err = verify_and_restore_gpu_migration(
            &mut target,
            &WardenGpuRestoreParams {
                expected_job_id: job_id,
                target_caps: &target_caps,
                custom_store: None,
                custom_sink_helper_overhead_bytes: 0,
            },
            &bad_bytes,
            &bundle.gpu_payload_bytes,
            &tracker,
            &dst_proxy,
            &mut dst_ctrl,
            &mut dst_driver,
        )
        .unwrap_err();
        assert!(matches!(err, GpuMigrationBridgeError::ManifestMismatch(_)));
        assert_eq!(target.phase(), GpuTargetPhase::Idle);
        assert_eq!(tracker.pending_residue_bytes(), 0);
        assert_eq!(dst_driver.process_state(100), None);
    };

    // 6a. Stripping GPU pinned range from manifest.pinned_ranges
    let mut stripped_pinned = bundle.manifest.clone();
    stripped_pinned.pinned_ranges.clear();
    assert_tampered_manifest_rejected(stripped_pinned);

    // 6b. Stripping GPU pinned range from manifest.peer_ranges
    let mut stripped_peer = bundle.manifest.clone();
    stripped_peer.peer_ranges.clear();
    assert_tampered_manifest_rejected(stripped_peer);

    // 6c. Wrong job_id in manifest
    let mut wrong_job = bundle.manifest.clone();
    wrong_job.job_id = JobId::new(3, 999);
    assert_tampered_manifest_rejected(wrong_job);

    // 6d. Wrong source_worker_id in manifest peer descriptor for this move
    let mut wrong_worker = bundle.manifest.clone();
    wrong_worker.peer_ranges[0].source_worker_id = 4242;
    assert_tampered_manifest_rejected(wrong_worker);

    // 6e. Pre-existing overlapping range in PeerResidueTracker is caught BEFORE restore.
    let mut target_overlap = GpuMigrationTarget::new(
        move_id,
        placement_epoch,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    let tracker_overlap = PeerResidueTracker::new();
    tracker_overlap
        .register_ranges(&[PeerRangeDescriptor {
            space_id: 1,
            guest_start: 0x1000_0000,
            len_bytes: 4096,
            source_worker_id: 7777,
            move_token: [0xEE; 32],
            placement_epoch: PlacementEpoch(1),
            source_generation: 1,
            origin_move_id: 1,
        }])
        .unwrap();
    let mut dst_ctrl = MockSandboxProcessControl::new(8 * MIB, 2 * MIB);
    let mut dst_driver = MockCudaCheckpointDriver::new(true);
    let err = verify_and_restore_gpu_migration(
        &mut target_overlap,
        &WardenGpuRestoreParams {
            expected_job_id: job_id,
            target_caps: &target_caps,
            custom_store: None,
            custom_sink_helper_overhead_bytes: 0,
        },
        &bundle.manifest_bytes,
        &bundle.gpu_payload_bytes,
        &tracker_overlap,
        &dst_proxy,
        &mut dst_ctrl,
        &mut dst_driver,
    )
    .unwrap_err();
    assert!(matches!(err, GpuMigrationBridgeError::Snapshot(_)));
    assert_eq!(target_overlap.phase(), GpuTargetPhase::Idle);
    assert_eq!(dst_driver.process_state(100), None);
}

// ---------------------------------------------------------------------------
// 7. Post-Freeze Rollback Failure Surfaces Both Original and Resume Errors
// ---------------------------------------------------------------------------

#[test]
fn post_freeze_dirty_source_and_resume_failure_returns_rollback_failed() {
    let vram_size = MIB;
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
    let mut src_ctrl = MockSandboxProcessControl::new(8 * MIB, 2 * MIB);
    src_ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    let weights = deterministic_weights(vram_size as usize, 0x66);
    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(100, src_uuid, weights, Some(102));
    // Fault the CUDA restore thread (tid 102) so automatic abort_and_resume_source fails.
    src_driver.inject_fault_during_restore = Some(DeviceMappingFault {
        tgid: 100,
        tid: 102,
        fault_addr: 0x1000,
    });

    let dst_gpu = h100_gpu(2, 0x300, 0x88);
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = make_target_caps(dst_proxy.assigned_gpus());

    let mut source = GpuMigrationSource::new(
        202,
        1,
        10,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    source.prepare(&src_proxy, &pinned, &target_caps).unwrap();

    let precopy = PreCopySession::new(PreCopyPolicy::default_voluntary());
    let mut failing_dirty = MockDirtySource {
        dirty_ranges: vec![],
        cpu_pinned: vec![],
        fail_take: true,
    };

    let err = capture_gpu_migration_bundle(
        &mut source,
        &WardenGpuCaptureParams {
            job_id: JobId::new(1, 202),
            base_manifest_id: None,
            move_token: [0x24; 32],
            source_generation: 1,
            fence: MigrationLeaseFence::new(LeaseTerm(1), LeaderTerm(1), 50_000),
            now_ns: 1_000,
            custom_store: None,
            custom_sink_helper_overhead_bytes: 0,
        },
        &precopy,
        &mut failing_dirty,
        &src_proxy,
        &pinned,
        &backing,
        &mut src_ctrl,
        &mut src_driver,
    )
    .unwrap_err();

    let GpuMigrationBridgeError::RollbackFailed {
        ref cause,
        ref resume_err,
    } = err
    else {
        panic!("expected RollbackFailed, got {err:?}");
    };
    assert!(
        cause.contains("injected dirty-log read failure"),
        "expected original dirty-source cause, got: {cause}"
    );
    assert!(
        matches!(
            resume_err.as_ref(),
            GpuMigrationError::Snapshot(msg) if msg.contains("tid 102") && msg.contains("0x1000")
        ),
        "unexpected resume_err: {resume_err:?}"
    );

    let err_source = err
        .source()
        .expect("RollbackFailed::source() must return resume_err");
    assert_eq!(
        err_source.downcast_ref::<GpuMigrationError>(),
        Some(resume_err.as_ref())
    );
    assert_eq!(err_source.to_string(), resume_err.to_string());

    let display = err.to_string();
    assert!(
        display.contains(cause),
        "Display must mention original cause: {display}"
    );
    assert!(
        display.contains(&resume_err.to_string()),
        "Display must mention resume error: {display}"
    );

    assert_eq!(src_driver.lock_call_count, 1);
    assert_eq!(src_driver.restore_call_count, 1);
    assert_eq!(source.phase(), GpuMigrationPhase::Aborted);
    assert!(src_ctrl.is_world_stopped());
}

// ---------------------------------------------------------------------------
// 8. Chained-Move Bundle Consistency (Carried-Over vs Current-Move Descriptors)
// ---------------------------------------------------------------------------

struct ChainedMoveFixture {
    job_id: JobId,
    earlier_move_id: u64,
    earlier_worker_id: u64,
    earlier_epoch: PlacementEpoch,
    move_id: u64,
    placement_epoch: u64,
    source_worker_id: u64,
    src_uuid: GpuUuid,
    dst_uuid: GpuUuid,
    weights: Vec<u8>,
    dst_proxy: NvidiaProxy<MockNvidiaBroker>,
    target_caps: GpuTargetCapabilities,
    chained_manifest: TransientMigrationManifest,
    gpu_payload: rvisor_warden_gpu::migration::GpuMigrationPayload,
    gpu_payload_bytes: Vec<u8>,
}

fn build_chained_move_fixture() -> ChainedMoveFixture {
    let vram_size = MIB;
    let job_id = JobId::new(4, 400);
    let earlier_move_id = 10;
    let earlier_worker_id = 1001;
    let earlier_epoch = PlacementEpoch(2);
    let move_id = 20;
    let placement_epoch = 5;
    let source_worker_id = 2002;

    let src_gpu = h100_gpu(0, 0x100, 0x21);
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
    let dma = GuestRange::new(0x1000_0000, 8192);
    let ext = backing.alloc_extent(AddressSpaceId(1), dma, vec![0x77; 8192], false);
    pinned
        .pin_range(
            gpu0.broker_fd,
            AddressSpaceId(1),
            dma,
            ext,
            None,
            &mut backing,
        )
        .unwrap();

    let mut src_ctrl = MockSandboxProcessControl::new(8 * MIB, 2 * MIB);
    src_ctrl.add_task(TaskInfo {
        tid: 100,
        tgid: 100,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    let weights = deterministic_weights(vram_size as usize, 0x71);
    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(100, src_uuid, weights.clone(), Some(102));

    let dst_gpu = h100_gpu(2, 0x300, 0x91);
    let dst_uuid = dst_gpu.uuid;
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let target_caps = make_target_caps(dst_proxy.assigned_gpus());

    let mut source = GpuMigrationSource::new(
        move_id,
        placement_epoch,
        source_worker_id,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    source.prepare(&src_proxy, &pinned, &target_caps).unwrap();

    let precopy = PreCopySession::new(PreCopyPolicy::default_voluntary());
    let mut dirty = MockDirtySource {
        dirty_ranges: vec![],
        cpu_pinned: vec![],
        fail_take: false,
    };
    let bundle = capture_gpu_migration_bundle(
        &mut source,
        &WardenGpuCaptureParams {
            job_id,
            base_manifest_id: None,
            move_token: [0xBB; 32],
            source_generation: 2,
            fence: MigrationLeaseFence::new(LeaseTerm(1), LeaderTerm(1), 50_000),
            now_ns: 1_000,
            custom_store: None,
            custom_sink_helper_overhead_bytes: 0,
        },
        &precopy,
        &mut dirty,
        &src_proxy,
        &pinned,
        &backing,
        &mut src_ctrl,
        &mut src_driver,
    )
    .unwrap();

    // Worker B still holds unpulled residue from move 10 (Worker A, epoch 2) when moving to C.
    let worker_b_tracker = PeerResidueTracker::new();
    worker_b_tracker
        .register_ranges(&[PeerRangeDescriptor {
            space_id: 1,
            guest_start: 0x2000_0000,
            len_bytes: 4096,
            source_worker_id: earlier_worker_id,
            move_token: [0xAA; 32],
            placement_epoch: earlier_epoch,
            source_generation: 1,
            origin_move_id: earlier_move_id,
        }])
        .unwrap();
    let chained_peer_ranges = worker_b_tracker
        .export_chained_residue(
            &bundle.manifest.pinned_ranges,
            source_worker_id,
            move_id,
            [0xBB; 32],
            PlacementEpoch(placement_epoch),
            2,
        )
        .unwrap();
    assert_eq!(chained_peer_ranges.len(), 2);

    let mut chained_manifest = bundle.manifest;
    chained_manifest.peer_ranges = chained_peer_ranges;

    ChainedMoveFixture {
        job_id,
        earlier_move_id,
        earlier_worker_id,
        earlier_epoch,
        move_id,
        placement_epoch,
        source_worker_id,
        src_uuid,
        dst_uuid,
        weights,
        dst_proxy,
        target_caps,
        chained_manifest,
        gpu_payload: bundle.gpu_payload,
        gpu_payload_bytes: bundle.gpu_payload_bytes,
    }
}

#[test]
fn chained_move_bundle_accepts_carried_over_peer_descriptors_and_drains_both_origins() {
    let f = build_chained_move_fixture();

    validate_gpu_migration_bundle_consistency(
        &f.chained_manifest,
        f.job_id,
        f.move_id,
        f.placement_epoch,
        &f.gpu_payload,
    )
    .unwrap();

    let chained_manifest_bytes = f.chained_manifest.encode().unwrap();
    let mut target = GpuMigrationTarget::new(
        f.move_id,
        f.placement_epoch,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    let tracker = PeerResidueTracker::new();
    let mut dst_ctrl = MockSandboxProcessControl::new(8 * MIB, 2 * MIB);
    let mut dst_driver = MockCudaCheckpointDriver::new(true);

    let outcome = verify_and_restore_gpu_migration(
        &mut target,
        &WardenGpuRestoreParams {
            expected_job_id: f.job_id,
            target_caps: &f.target_caps,
            custom_store: None,
            custom_sink_helper_overhead_bytes: 0,
        },
        &chained_manifest_bytes,
        &f.gpu_payload_bytes,
        &tracker,
        &f.dst_proxy,
        &mut dst_ctrl,
        &mut dst_driver,
    )
    .unwrap();

    assert_eq!(target.phase(), GpuTargetPhase::Restored);
    assert_eq!(outcome.remapping.map_uuid(f.src_uuid), Some(f.dst_uuid));
    assert_eq!(dst_driver.process_vram(100), Some(f.weights.as_slice()));
    assert_eq!(tracker.pending_residue_bytes(), 8192 + 4096);

    let released_earlier = tracker.mark_pulled(1, 0x2000_0000, 4096).unwrap();
    assert_eq!(
        released_earlier,
        vec![ReleasedPeer {
            move_id: f.earlier_move_id,
            source_worker_id: f.earlier_worker_id,
        }]
    );
    let released_current = tracker.mark_pulled(1, 0x1000_0000, 8192).unwrap();
    assert_eq!(
        released_current,
        vec![ReleasedPeer {
            move_id: f.move_id,
            source_worker_id: f.source_worker_id,
        }]
    );
    assert_eq!(tracker.pending_residue_bytes(), 0);
}

#[test]
fn chained_move_bundle_rejects_documented_consistency_violations() {
    let f = build_chained_move_fixture();
    let current_idx = f
        .chained_manifest
        .peer_ranges
        .iter()
        .position(|d| d.origin_move_id == f.move_id)
        .unwrap();
    let carried_idx = f
        .chained_manifest
        .peer_ranges
        .iter()
        .position(|d| d.origin_move_id == f.earlier_move_id)
        .unwrap();

    // 1. manifest.validate() failures surface as Snapshot(InvalidManifest(_)).
    let mut zero_origin = f.chained_manifest.clone();
    zero_origin.peer_ranges[carried_idx].origin_move_id = 0;
    assert!(matches!(
        validate_gpu_migration_bundle_consistency(
            &zero_origin,
            f.job_id,
            f.move_id,
            f.placement_epoch,
            &f.gpu_payload,
        ),
        Err(GpuMigrationBridgeError::Snapshot(SnapshotError::InvalidManifest(msg)))
            if msg.contains("origin_move_id")
    ));

    let mut zero_worker = f.chained_manifest.clone();
    zero_worker.peer_ranges[carried_idx].source_worker_id = 0;
    assert!(matches!(
        validate_gpu_migration_bundle_consistency(
            &zero_worker,
            f.job_id,
            f.move_id,
            f.placement_epoch,
            &f.gpu_payload,
        ),
        Err(GpuMigrationBridgeError::Snapshot(SnapshotError::InvalidManifest(msg)))
            if msg.contains("source_worker_id")
    ));

    let mut overlapping_peers = f.chained_manifest.clone();
    overlapping_peers.peer_ranges[carried_idx].guest_start = 0x1000_1000;
    assert!(matches!(
        validate_gpu_migration_bundle_consistency(
            &overlapping_peers,
            f.job_id,
            f.move_id,
            f.placement_epoch,
            &f.gpu_payload,
        ),
        Err(GpuMigrationBridgeError::Snapshot(SnapshotError::InvalidManifest(msg)))
            if msg.contains("overlapping peer ranges")
    ));

    // 2. Bundle identity mismatches (job_id, move_id, placement_epoch on manifest or GPU payload).
    let mut wrong_job = f.chained_manifest.clone();
    wrong_job.job_id = JobId::new(4, 999);
    assert!(matches!(
        validate_gpu_migration_bundle_consistency(
            &wrong_job,
            f.job_id,
            f.move_id,
            f.placement_epoch,
            &f.gpu_payload,
        ),
        Err(GpuMigrationBridgeError::ManifestMismatch(msg)) if msg.contains("manifest job_id")
    ));

    let mut wrong_manifest_move = f.chained_manifest.clone();
    wrong_manifest_move.move_id = f.move_id + 1;
    assert!(matches!(
        validate_gpu_migration_bundle_consistency(
            &wrong_manifest_move,
            f.job_id,
            f.move_id,
            f.placement_epoch,
            &f.gpu_payload,
        ),
        Err(GpuMigrationBridgeError::ManifestMismatch(msg)) if msg.contains("manifest move_id")
    ));

    let mut wrong_payload_move = f.gpu_payload.clone();
    wrong_payload_move.move_id = f.move_id + 1;
    assert!(matches!(
        validate_gpu_migration_bundle_consistency(
            &f.chained_manifest,
            f.job_id,
            f.move_id,
            f.placement_epoch,
            &wrong_payload_move,
        ),
        Err(GpuMigrationBridgeError::ManifestMismatch(msg)) if msg.contains("GPU payload move_id")
    ));

    let mut wrong_manifest_epoch = f.chained_manifest.clone();
    wrong_manifest_epoch.placement_epoch = PlacementEpoch(f.placement_epoch + 1);
    assert!(matches!(
        validate_gpu_migration_bundle_consistency(
            &wrong_manifest_epoch,
            f.job_id,
            f.move_id,
            f.placement_epoch,
            &f.gpu_payload,
        ),
        Err(GpuMigrationBridgeError::ManifestMismatch(msg))
            if msg.contains("manifest placement_epoch")
    ));

    let mut wrong_payload_epoch = f.gpu_payload.clone();
    wrong_payload_epoch.placement_epoch = f.placement_epoch + 1;
    assert!(matches!(
        validate_gpu_migration_bundle_consistency(
            &f.chained_manifest,
            f.job_id,
            f.move_id,
            f.placement_epoch,
            &wrong_payload_epoch,
        ),
        Err(GpuMigrationBridgeError::ManifestMismatch(msg))
            if msg.contains("GPU payload placement_epoch")
    ));

    // 3. Descriptors minted by this move must match source_worker_id and placement_epoch,
    //    even though carried-over descriptors with the earlier move's worker/epoch are allowed.
    let assert_restore_rejected = |bad_manifest: TransientMigrationManifest, needle: &str| {
        let bad_bytes = bad_manifest.encode().unwrap();
        let mut target = GpuMigrationTarget::new(
            f.move_id,
            f.placement_epoch,
            GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
        )
        .unwrap();
        let tracker = PeerResidueTracker::new();
        let mut dst_ctrl = MockSandboxProcessControl::new(8 * MIB, 2 * MIB);
        let mut dst_driver = MockCudaCheckpointDriver::new(true);
        let err = verify_and_restore_gpu_migration(
            &mut target,
            &WardenGpuRestoreParams {
                expected_job_id: f.job_id,
                target_caps: &f.target_caps,
                custom_store: None,
                custom_sink_helper_overhead_bytes: 0,
            },
            &bad_bytes,
            &f.gpu_payload_bytes,
            &tracker,
            &f.dst_proxy,
            &mut dst_ctrl,
            &mut dst_driver,
        )
        .unwrap_err();
        assert!(
            matches!(err, GpuMigrationBridgeError::ManifestMismatch(ref msg) if msg.contains(needle)),
            "expected ManifestMismatch containing `{needle}`, got {err:?}"
        );
        assert_eq!(target.phase(), GpuTargetPhase::Idle);
        assert_eq!(tracker.pending_residue_bytes(), 0);
        assert_eq!(dst_driver.process_state(100), None);
    };

    let mut current_wrong_worker = f.chained_manifest.clone();
    current_wrong_worker.peer_ranges[current_idx].source_worker_id = f.earlier_worker_id;
    assert_restore_rejected(current_wrong_worker, "source_worker_id");

    let mut current_wrong_epoch = f.chained_manifest.clone();
    current_wrong_epoch.peer_ranges[current_idx].placement_epoch = f.earlier_epoch;
    assert_restore_rejected(current_wrong_epoch, "placement_epoch");

    // Retagging a carried-over descriptor with this move's ID subjects it to current-move checks.
    let mut misattributed_carried = f.chained_manifest.clone();
    misattributed_carried.peer_ranges[carried_idx].origin_move_id = f.move_id;
    assert_restore_rejected(misattributed_carried, "source_worker_id");

    // 4. Truncating GPU-pinned coverage in either manifest.pinned_ranges or manifest.peer_ranges.
    let mut truncated_pinned = f.chained_manifest.clone();
    truncated_pinned.pinned_ranges[0].len_bytes = 4096;
    assert_restore_rejected(truncated_pinned, "missing from manifest pinned_ranges");

    let mut truncated_peer = f.chained_manifest.clone();
    truncated_peer.peer_ranges[current_idx].len_bytes = 4096;
    assert_restore_rejected(truncated_peer, "missing from manifest peer_ranges");
}
