#![forbid(unsafe_code)]

//! End-to-end integration tests for the `rvisor-warden` M11 L8 GPU live
//! migration bridge (`rvisor_warden::gpu_migration`, GPU Roadmap Step 14).

use std::error::Error as _;

use rvisor_blob::{BlobStore, MemoryStore};
use rvisor_kernel_core::GuestRange;
use rvisor_protocol::{JobId, LeaderTerm, LeaseTerm, PlacementEpoch};
use rvisor_warden::gpu_migration::{
    GpuMigrationBridgeError, GpuPinnedDirtySource, WardenGpuCaptureParams,
    WardenGpuMigrationBundle, WardenGpuRestoreOutcome, WardenGpuRestoreParams,
    capture_gpu_migration_bundle, enforce_authority_lease_fence, enforce_migration_lease_fence,
    export_pinned_guest_ranges, guest_page_range_to_pinned_range, pinned_range_to_guest_page_range,
    validate_gpu_migration_bundle_consistency, verify_and_restore_gpu_migration,
};
use rvisor_warden_gpu::migration::{
    GpuMigrationError, GpuMigrationPayload, GpuMigrationPhase, GpuMigrationSource,
    GpuMigrationTarget, GpuTargetCapabilities, GpuTargetPhase, gpu_class_for_assigned,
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

struct RigSpec<'a> {
    move_id: u64,
    placement_epoch: u64,
    source_worker_id: u64,
    vram_size: u64,
    base_limit: u64,
    base_usage: u64,
    src_uuid_byte: u8,
    dst_minor: u32,
    dst_gpu_id: u32,
    dst_uuid_byte: u8,
    weight_seed: u8,
    restore_tid: Option<u32>,
    storage_mode: CheckpointStorageMode,
    pins: &'a [(u64, u64, u64, u8)],
}

impl RigSpec<'static> {
    fn single(move_id: u64, placement_epoch: u64, source_worker_id: u64) -> Self {
        Self {
            move_id,
            placement_epoch,
            source_worker_id,
            vram_size: MIB,
            base_limit: 8 * MIB,
            base_usage: 2 * MIB,
            src_uuid_byte: 0x11,
            dst_minor: 2,
            dst_gpu_id: 0x300,
            dst_uuid_byte: 0x88,
            weight_seed: 0x44,
            restore_tid: Some(102),
            storage_mode: CheckpointStorageMode::GuestRam,
            pins: &[],
        }
    }
}

struct TargetEnv {
    move_id: u64,
    placement_epoch: u64,
    base_limit: u64,
    base_usage: u64,
    storage_mode: CheckpointStorageMode,
    dst_uuid: GpuUuid,
    dst_proxy: NvidiaProxy<MockNvidiaBroker>,
    target_caps: GpuTargetCapabilities,
}

impl TargetEnv {
    fn restore(
        &self,
        job_id: JobId,
        manifest_bytes: &[u8],
        gpu_payload_bytes: &[u8],
        tracker: &PeerResidueTracker,
        custom_store: Option<&dyn BlobStore>,
    ) -> (
        Result<WardenGpuRestoreOutcome, GpuMigrationBridgeError>,
        GpuMigrationTarget,
        MockSandboxProcessControl,
        MockCudaCheckpointDriver,
    ) {
        let cfg = SnapshotConfig {
            storage_mode: self.storage_mode,
            ..SnapshotConfig::default()
        };
        let mut target = GpuMigrationTarget::new(
            self.move_id,
            self.placement_epoch,
            GpuSnapshotOrchestrator::new(cfg),
        )
        .unwrap();
        let mut dst_ctrl = MockSandboxProcessControl::new(self.base_limit, self.base_usage);
        let mut dst_driver = MockCudaCheckpointDriver::new(true);
        let res = verify_and_restore_gpu_migration(
            &mut target,
            &WardenGpuRestoreParams {
                expected_job_id: job_id,
                target_caps: &self.target_caps,
                custom_store,
                custom_sink_helper_overhead_bytes: 0,
            },
            manifest_bytes,
            gpu_payload_bytes,
            tracker,
            &self.dst_proxy,
            &mut dst_ctrl,
            &mut dst_driver,
        );
        (res, target, dst_ctrl, dst_driver)
    }
}

struct SingleGpuRig {
    src_uuid: GpuUuid,
    src_proxy: NvidiaProxy<MockNvidiaBroker>,
    backing: InMemoryExtentBacking,
    pinned: PinnedExtentTracker,
    src_ctrl: MockSandboxProcessControl,
    weights: Vec<u8>,
    src_driver: MockCudaCheckpointDriver,
    source: GpuMigrationSource,
    target: TargetEnv,
}

impl SingleGpuRig {
    fn new(spec: RigSpec<'_>) -> Self {
        let src_gpu = h100_gpu(0, 0x100, spec.src_uuid_byte);
        let src_uuid = src_gpu.uuid;
        let src_proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![src_gpu.clone()]),
            vec![src_gpu],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let ctl = src_proxy.open_ctl(0).unwrap();
        let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
        seed_checkpointable_vram(&src_proxy, 0xC100, 0, spec.vram_size);

        let mut backing = InMemoryExtentBacking::new();
        let mut pinned = PinnedExtentTracker::new();
        for &(space_id, guest_start, len, fill) in spec.pins {
            let range = GuestRange::new(guest_start, len);
            let ext = backing.alloc_extent(
                AddressSpaceId(space_id),
                range,
                vec![fill; len as usize],
                false,
            );
            pinned
                .pin_range(
                    gpu0.broker_fd,
                    AddressSpaceId(space_id),
                    range,
                    ext,
                    None,
                    &mut backing,
                )
                .unwrap();
        }

        let mut src_ctrl = MockSandboxProcessControl::new(spec.base_limit, spec.base_usage);
        src_ctrl.add_task(TaskInfo {
            tid: 100,
            tgid: 100,
            is_leader: true,
            open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
        });
        let weights = deterministic_weights(spec.vram_size as usize, spec.weight_seed);
        let mut src_driver = MockCudaCheckpointDriver::new(true);
        src_driver.register_process(100, src_uuid, weights.clone(), spec.restore_tid);

        let dst_gpu = h100_gpu(spec.dst_minor, spec.dst_gpu_id, spec.dst_uuid_byte);
        let dst_uuid = dst_gpu.uuid;
        let dst_proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![dst_gpu.clone()]),
            vec![dst_gpu],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let target_caps = make_target_caps(dst_proxy.assigned_gpus());

        let cfg = SnapshotConfig {
            storage_mode: spec.storage_mode,
            ..SnapshotConfig::default()
        };
        let mut source = GpuMigrationSource::new(
            spec.move_id,
            spec.placement_epoch,
            spec.source_worker_id,
            GpuSnapshotOrchestrator::new(cfg),
        )
        .unwrap();
        source.prepare(&src_proxy, &pinned, &target_caps).unwrap();

        Self {
            src_uuid,
            src_proxy,
            backing,
            pinned,
            src_ctrl,
            weights,
            src_driver,
            source,
            target: TargetEnv {
                move_id: spec.move_id,
                placement_epoch: spec.placement_epoch,
                base_limit: spec.base_limit,
                base_usage: spec.base_usage,
                storage_mode: spec.storage_mode,
                dst_uuid,
                dst_proxy,
                target_caps,
            },
        }
    }

    fn capture(
        &mut self,
        params: &WardenGpuCaptureParams<'_>,
        dirty: &mut MockDirtySource,
    ) -> Result<WardenGpuMigrationBundle, GpuMigrationBridgeError> {
        let precopy = PreCopySession::new(PreCopyPolicy::default_voluntary());
        capture_gpu_migration_bundle(
            &mut self.source,
            params,
            &precopy,
            dirty,
            &self.src_proxy,
            &self.pinned,
            &self.backing,
            &mut self.src_ctrl,
            &mut self.src_driver,
        )
    }
}

fn default_capture_params<'a>(
    job_id: JobId,
    move_token: [u8; 32],
    custom_store: Option<&'a dyn BlobStore>,
) -> WardenGpuCaptureParams<'a> {
    WardenGpuCaptureParams {
        job_id,
        base_manifest_id: None,
        move_token,
        source_generation: 1,
        fence: MigrationLeaseFence::new(LeaseTerm(1), LeaderTerm(1), 50_000),
        now_ns: 1_000,
        custom_store,
        custom_sink_helper_overhead_bytes: 0,
    }
}

#[test]
fn end_to_end_gpu_live_migration_with_precopy_pinned_residue_and_peer_drain() {
    let job_id = JobId::new(1, 500);
    let move_id = 42;
    let source_worker_id = 1001;
    let mut rig = SingleGpuRig::new(RigSpec {
        vram_size: 2 * MIB,
        base_usage: 4 * MIB,
        dst_minor: 3,
        dst_gpu_id: 0x400,
        dst_uuid_byte: 0x99,
        weight_seed: 9,
        pins: &[(1, 0x1000_0000, 8192, 0xAA), (2, 0x3000_0000, 4096, 0xBB)],
        ..RigSpec::single(move_id, 3, source_worker_id)
    });

    let mut dirty = MockDirtySource {
        dirty_ranges: vec![GuestPageRange::new(1, 0x2000_0000, 4096).unwrap()],
        cpu_pinned: vec![],
        fail_take: false,
    };
    let params = default_capture_params(job_id, [0xAB; 32], None);
    let bundle = rig.capture(&params, &mut dirty).unwrap();
    assert_eq!(rig.source.phase(), GpuMigrationPhase::FrozenCheckpointed);
    assert_eq!(bundle.manifest.pinned_ranges.len(), 2);
    assert_eq!(bundle.manifest.peer_ranges.len(), 3);

    let residue_tracker = PeerResidueTracker::new();
    let (res, target, dst_ctrl, dst_driver) = rig.target.restore(
        job_id,
        &bundle.manifest_bytes,
        &bundle.gpu_payload_bytes,
        &residue_tracker,
        None,
    );
    let outcome = res.unwrap();
    assert_eq!(target.phase(), GpuTargetPhase::Restored);
    assert_eq!(
        outcome.remapping.map_uuid(rig.src_uuid),
        Some(rig.target.dst_uuid)
    );
    assert_eq!(dst_driver.process_gpu_uuid(100), Some(rig.target.dst_uuid));
    assert_eq!(dst_driver.process_vram(100), Some(rig.weights.as_slice()));
    assert_eq!(rig.target.dst_proxy.gate().state(), GateState::Open);
    assert_eq!(dst_ctrl.memory_headroom_bytes(), 0);

    assert_eq!(residue_tracker.pending_residue_bytes(), 16_384);
    assert!(!residue_tracker.can_start_voluntary_op());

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

    let commit = rig
        .source
        .commit_and_release_source(&rig.src_proxy)
        .unwrap();
    let expected_slot = GpuSlotKey::whole_gpu(0, rig.src_uuid);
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

#[test]
fn custom_storage_live_migration_via_blob_store_sink() {
    let job_id = JobId::new(2, 600);
    let mut rig = SingleGpuRig::new(RigSpec {
        vram_size: 2 * MIB,
        base_limit: 6 * MIB,
        base_usage: 5 * MIB,
        src_uuid_byte: 0x31,
        dst_uuid_byte: 0x81,
        weight_seed: 0x5C,
        storage_mode: CheckpointStorageMode::CustomStorage,
        ..RigSpec::single(77, 5, 2002)
    });

    let store = MemoryStore::new();
    let mut dirty = MockDirtySource {
        dirty_ranges: vec![],
        cpu_pinned: vec![],
        fail_take: false,
    };
    let params = default_capture_params(job_id, [0xCD; 32], Some(&store));
    let bundle = rig.capture(&params, &mut dirty).unwrap();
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

    let residue_no_store = PeerResidueTracker::new();
    let (res, target_no_store, _, dst_driver_no_store) = rig.target.restore(
        job_id,
        &bundle.manifest_bytes,
        &bundle.gpu_payload_bytes,
        &residue_no_store,
        None,
    );
    assert!(matches!(
        res.unwrap_err(),
        GpuMigrationBridgeError::ManifestMismatch(_)
    ));
    assert_eq!(target_no_store.phase(), GpuTargetPhase::Idle);
    assert_eq!(dst_driver_no_store.process_state(100), None);

    let residue = PeerResidueTracker::new();
    let (res, target, dst_ctrl, dst_driver) = rig.target.restore(
        job_id,
        &bundle.manifest_bytes,
        &bundle.gpu_payload_bytes,
        &residue,
        Some(&store),
    );
    let outcome = res.unwrap();
    assert_eq!(target.phase(), GpuTargetPhase::Restored);
    assert_eq!(
        outcome.remapping.map_uuid(rig.src_uuid),
        Some(rig.target.dst_uuid)
    );
    assert_eq!(dst_driver.process_gpu_uuid(100), Some(rig.target.dst_uuid));
    assert_eq!(dst_driver.process_vram(100), Some(rig.weights.as_slice()));
    assert_eq!(dst_ctrl.memory_headroom_bytes(), 0);
}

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
        cpu_pinned: vec![GuestPageRange::new(1, 0x1000_1000, 4096).unwrap()],
        fail_take: false,
    };
    let mut adapter = GpuPinnedDirtySource::new(&mut inner, &pinned).unwrap();
    assert_eq!(adapter.gpu_pinned_ranges().len(), 1);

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

#[test]
fn lease_fence_expiry_and_authority_revocation_fence_source_immediately() {
    let mut rig = SingleGpuRig::new(RigSpec {
        restore_tid: None,
        ..RigSpec::single(101, 1, 10)
    });

    let mut dirty = MockDirtySource {
        dirty_ranges: vec![],
        cpu_pinned: vec![],
        fail_take: false,
    };
    let mut expired = default_capture_params(JobId::new(1, 101), [0x11; 32], None);
    expired.fence = MigrationLeaseFence::new(LeaseTerm(1), LeaderTerm(1), 5_000);
    expired.now_ns = 5_000;
    let err = rig.capture(&expired, &mut dirty).unwrap_err();
    assert!(matches!(err, GpuMigrationBridgeError::LeaseFenced));
    assert_eq!(rig.source.phase(), GpuMigrationPhase::Fenced);
    assert_eq!(rig.src_driver.lock_call_count, 0);
    assert_eq!(rig.src_proxy.gate().state(), GateState::Fenced);
    assert!(
        rig.src_proxy
            .passthrough()
            .in_flight_tracker()
            .is_lease_fenced()
    );

    let src_gpu2 = h100_gpu(0, 0x100, 0x12);
    let src_proxy2 = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu2.clone()]),
        vec![src_gpu2],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    seed_checkpointable_vram(&src_proxy2, 0xC100, 0, MIB);
    let mut source2 = GpuMigrationSource::new(
        102,
        1,
        10,
        GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
    )
    .unwrap();
    source2
        .prepare(&src_proxy2, &rig.pinned, &rig.target.target_caps)
        .unwrap();

    let authority =
        MigrationFenceAuthority::new(PlacementEpoch(1), LeaderTerm(1), LeaseTerm(1), 100_000);
    enforce_authority_lease_fence(&mut source2, &src_proxy2, &authority, 1_000).unwrap();
    authority.expire_lease();
    let err2 =
        enforce_authority_lease_fence(&mut source2, &src_proxy2, &authority, 1_001).unwrap_err();
    assert!(matches!(err2, GpuMigrationBridgeError::LeaseFenced));
    assert_eq!(source2.phase(), GpuMigrationPhase::Fenced);
    assert_eq!(src_proxy2.gate().state(), GateState::Fenced);

    let valid_fence = MigrationLeaseFence::new(LeaseTerm(1), LeaderTerm(1), 999_999);
    assert!(matches!(
        enforce_migration_lease_fence(&mut source2, &src_proxy2, &valid_fence, 1_002),
        Err(GpuMigrationBridgeError::LeaseFenced)
    ));
}

#[test]
fn post_freeze_dirty_source_error_rolls_back_frozen_source_cleanly() {
    let mut rig = SingleGpuRig::new(RigSpec::single(201, 1, 10));
    let mut failing_dirty = MockDirtySource {
        dirty_ranges: vec![],
        cpu_pinned: vec![],
        fail_take: true,
    };
    let params = default_capture_params(JobId::new(1, 201), [0x22; 32], None);
    let err = rig.capture(&params, &mut failing_dirty).unwrap_err();
    assert!(matches!(err, GpuMigrationBridgeError::Snapshot(_)));
    assert_eq!(rig.src_driver.lock_call_count, 1);
    assert_eq!(rig.source.phase(), GpuMigrationPhase::Aborted);
    assert!(!rig.src_ctrl.is_world_stopped());
    assert_eq!(rig.src_proxy.gate().state(), GateState::Open);
    assert_eq!(rig.src_ctrl.memory_headroom_bytes(), 0);
    assert_eq!(
        rig.src_driver.process_state(100),
        Some(MockCudaProcessState::Running)
    );
    assert_eq!(
        rig.src_driver.process_vram(100),
        Some(rig.weights.as_slice())
    );
}

#[test]
fn target_anti_tamper_rejects_stripped_pins_identity_mismatch_and_overlapping_residue() {
    let job_id = JobId::new(3, 300);
    let mut rig = SingleGpuRig::new(RigSpec {
        restore_tid: None,
        pins: &[(1, 0x1000_0000, 4096, 0x99)],
        ..RigSpec::single(301, 4, 9001)
    });
    let mut dirty = MockDirtySource {
        dirty_ranges: vec![],
        cpu_pinned: vec![],
        fail_take: false,
    };
    let params = default_capture_params(job_id, [0x33; 32], None);
    let bundle = rig.capture(&params, &mut dirty).unwrap();

    let assert_tampered_manifest_rejected = |bad_manifest: TransientMigrationManifest| {
        let bad_bytes = bad_manifest.encode().unwrap();
        let tracker = PeerResidueTracker::new();
        let (res, target, _, dst_driver) = rig.target.restore(
            job_id,
            &bad_bytes,
            &bundle.gpu_payload_bytes,
            &tracker,
            None,
        );
        assert!(matches!(
            res.unwrap_err(),
            GpuMigrationBridgeError::ManifestMismatch(_)
        ));
        assert_eq!(target.phase(), GpuTargetPhase::Idle);
        assert_eq!(tracker.pending_residue_bytes(), 0);
        assert_eq!(dst_driver.process_state(100), None);
    };

    let mut stripped_pinned = bundle.manifest.clone();
    stripped_pinned.pinned_ranges.clear();
    assert_tampered_manifest_rejected(stripped_pinned);

    let mut stripped_peer = bundle.manifest.clone();
    stripped_peer.peer_ranges.clear();
    assert_tampered_manifest_rejected(stripped_peer);

    let mut wrong_job = bundle.manifest.clone();
    wrong_job.job_id = JobId::new(3, 999);
    assert_tampered_manifest_rejected(wrong_job);

    let mut wrong_worker = bundle.manifest.clone();
    wrong_worker.peer_ranges[0].source_worker_id = 4242;
    assert_tampered_manifest_rejected(wrong_worker);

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
    let (res, target_overlap, _, dst_driver) = rig.target.restore(
        job_id,
        &bundle.manifest_bytes,
        &bundle.gpu_payload_bytes,
        &tracker_overlap,
        None,
    );
    assert!(matches!(
        res.unwrap_err(),
        GpuMigrationBridgeError::Snapshot(_)
    ));
    assert_eq!(target_overlap.phase(), GpuTargetPhase::Idle);
    assert_eq!(dst_driver.process_state(100), None);
}

#[test]
fn post_freeze_dirty_source_and_resume_failure_returns_rollback_failed() {
    let mut rig = SingleGpuRig::new(RigSpec {
        weight_seed: 0x66,
        ..RigSpec::single(202, 1, 10)
    });
    rig.src_driver.inject_fault_during_restore = Some(DeviceMappingFault {
        tgid: 100,
        tid: 102,
        fault_addr: 0x1000,
    });

    let mut failing_dirty = MockDirtySource {
        dirty_ranges: vec![],
        cpu_pinned: vec![],
        fail_take: true,
    };
    let params = default_capture_params(JobId::new(1, 202), [0x24; 32], None);
    let err = rig.capture(&params, &mut failing_dirty).unwrap_err();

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

    assert_eq!(rig.src_driver.lock_call_count, 1);
    assert_eq!(rig.src_driver.restore_call_count, 1);
    assert_eq!(rig.source.phase(), GpuMigrationPhase::Aborted);
    assert!(rig.src_ctrl.is_world_stopped());
    assert_eq!(rig.src_proxy.gate().state(), GateState::Armed);
    assert_eq!(rig.src_ctrl.memory_headroom_bytes(), 0);
}

struct ChainedMoveFixture {
    job_id: JobId,
    earlier_move_id: u64,
    earlier_worker_id: u64,
    earlier_epoch: PlacementEpoch,
    move_id: u64,
    placement_epoch: u64,
    source_worker_id: u64,
    src_uuid: GpuUuid,
    weights: Vec<u8>,
    target: TargetEnv,
    chained_manifest: TransientMigrationManifest,
    gpu_payload: GpuMigrationPayload,
    gpu_payload_bytes: Vec<u8>,
}

fn build_chained_move_fixture() -> ChainedMoveFixture {
    let job_id = JobId::new(4, 400);
    let earlier_move_id = 10;
    let earlier_worker_id = 1001;
    let earlier_epoch = PlacementEpoch(2);
    let move_id = 20;
    let placement_epoch = 5;
    let source_worker_id = 2002;

    let mut rig = SingleGpuRig::new(RigSpec {
        src_uuid_byte: 0x21,
        dst_uuid_byte: 0x91,
        weight_seed: 0x71,
        pins: &[(1, 0x1000_0000, 8192, 0x77)],
        ..RigSpec::single(move_id, placement_epoch, source_worker_id)
    });
    let mut dirty = MockDirtySource {
        dirty_ranges: vec![],
        cpu_pinned: vec![],
        fail_take: false,
    };
    let mut params = default_capture_params(job_id, [0xBB; 32], None);
    params.source_generation = 2;
    let bundle = rig.capture(&params, &mut dirty).unwrap();

    // Worker B carries unpulled residue from move 10 (Worker A, epoch 2) into move 20.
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
        src_uuid: rig.src_uuid,
        weights: rig.weights,
        target: rig.target,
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
    let tracker = PeerResidueTracker::new();
    let (res, target, _, dst_driver) = f.target.restore(
        f.job_id,
        &chained_manifest_bytes,
        &f.gpu_payload_bytes,
        &tracker,
        None,
    );
    let outcome = res.unwrap();

    assert_eq!(target.phase(), GpuTargetPhase::Restored);
    assert_eq!(
        outcome.remapping.map_uuid(f.src_uuid),
        Some(f.target.dst_uuid)
    );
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

    type ManifestCase<'a> = (&'a dyn Fn(&mut TransientMigrationManifest), &'static str);
    type PayloadCase<'a> = (&'a dyn Fn(&mut GpuMigrationPayload), &'static str);

    // Unencodable manifest.validate() failures cannot go through encode().
    let validate_cases: &[ManifestCase<'_>] = &[
        (
            &|m| m.peer_ranges[carried_idx].origin_move_id = 0,
            "origin_move_id",
        ),
        (
            &|m| m.peer_ranges[carried_idx].source_worker_id = 0,
            "source_worker_id",
        ),
        (
            &|m| m.peer_ranges[carried_idx].guest_start = 0x1000_1000,
            "overlapping peer ranges",
        ),
    ];
    for (i, &(mutate, needle)) in validate_cases.iter().enumerate() {
        let case = format!("validate case {i} (`{needle}`)");
        let mut manifest = f.chained_manifest.clone();
        mutate(&mut manifest);
        let err = validate_gpu_migration_bundle_consistency(
            &manifest,
            f.job_id,
            f.move_id,
            f.placement_epoch,
            &f.gpu_payload,
        )
        .expect_err(&case);
        assert!(
            matches!(
                err,
                GpuMigrationBridgeError::Snapshot(SnapshotError::InvalidManifest(ref msg))
                    if msg.contains(needle)
            ),
            "{case}: got {err:?}"
        );
    }

    let assert_restore_rejected = |case: &str,
                                   manifest: &TransientMigrationManifest,
                                   payload_bytes: &[u8],
                                   needle: &str| {
        let manifest_bytes = manifest.encode().unwrap();
        let tracker = PeerResidueTracker::new();
        let (res, target, _, dst_driver) =
            f.target
                .restore(f.job_id, &manifest_bytes, payload_bytes, &tracker, None);
        let err = res.expect_err(case);
        assert!(
            matches!(err, GpuMigrationBridgeError::ManifestMismatch(ref msg) if msg.contains(needle)),
            "{case}: expected ManifestMismatch containing `{needle}`, got {err:?}"
        );
        assert_eq!(target.phase(), GpuTargetPhase::Idle, "{case}");
        assert_eq!(tracker.pending_residue_bytes(), 0, "{case}");
        assert_eq!(dst_driver.process_state(100), None, "{case}");
    };

    let manifest_cases: &[ManifestCase<'_>] = &[
        (&|m| m.job_id = JobId::new(4, 999), "manifest job_id"),
        (&|m| m.move_id = f.move_id + 1, "manifest move_id"),
        (
            &|m| m.placement_epoch = PlacementEpoch(f.placement_epoch + 1),
            "manifest placement_epoch",
        ),
        (
            &|m| m.peer_ranges[current_idx].source_worker_id = f.earlier_worker_id,
            "source_worker_id",
        ),
        (
            &|m| m.peer_ranges[current_idx].placement_epoch = f.earlier_epoch,
            "placement_epoch",
        ),
        (
            &|m| m.peer_ranges[carried_idx].origin_move_id = f.move_id,
            "source_worker_id",
        ),
        (
            &|m| m.pinned_ranges[0].len_bytes = 4096,
            "missing from manifest pinned_ranges",
        ),
        (
            &|m| {
                m.pinned_ranges[0].guest_start = 0x1000_1000;
                m.pinned_ranges[0].len_bytes = 4096;
            },
            "missing from manifest pinned_ranges",
        ),
        (
            &|m| m.pinned_ranges[0].space_id = 2,
            "missing from manifest pinned_ranges",
        ),
        (
            &|m| m.peer_ranges[current_idx].len_bytes = 4096,
            "missing from manifest peer_ranges",
        ),
    ];
    for (i, &(mutate, needle)) in manifest_cases.iter().enumerate() {
        let mut manifest = f.chained_manifest.clone();
        mutate(&mut manifest);
        assert_restore_rejected(
            &format!("manifest case {i}"),
            &manifest,
            &f.gpu_payload_bytes,
            needle,
        );
    }

    let payload_cases: &[PayloadCase<'_>] = &[
        (&|p| p.move_id = f.move_id + 1, "GPU payload move_id"),
        (
            &|p| p.placement_epoch = f.placement_epoch + 1,
            "GPU payload placement_epoch",
        ),
    ];
    for (i, &(mutate, needle)) in payload_cases.iter().enumerate() {
        let mut payload = f.gpu_payload.clone();
        mutate(&mut payload);
        let payload_bytes = payload.encode().unwrap();
        assert_restore_rejected(
            &format!("payload case {i}"),
            &f.chained_manifest,
            &payload_bytes,
            needle,
        );
    }
}
