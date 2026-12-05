#![forbid(unsafe_code)]

//! End-to-end integration tests for the `rvisor-warden` GPU snapshot/restore
//! bridge (`rvisor_warden::gpu_snapshot`, GPU Roadmap Step 13).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::{BlobStore, IndexEnvelope, IndexKind, LocalDirStore, MemoryStore};
use rvisor_kernel_core::GuestRange;
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden::gpu_snapshot::{
    BlobStoreCustomStorageSink, GpuSnapshotBridgeError, capture_gpu_snapshot,
    decode_gpu_config_flags, load_gpu_extent_tree, pack_gpu_config_flags,
    restore_gpu_from_manifest, resume_gpu_snapshot, unpack_gpu_snapshot_meta,
    validate_control_snapshot_request, validate_gpu_manifest_for_restore,
};
use rvisor_warden_gpu::nvidia::{
    GateState, GpuUuid, HostGpuConfig, MigSliceAssignment, MockNvidiaBroker, NvidiaProxy,
};
use rvisor_warden_gpu::object_tree::{
    NonCheckpointableReason, RmClientHandle, RmObjectHandle, RmObjectKind,
};
use rvisor_warden_gpu::passthrough::CapabilityMask;
use rvisor_warden_gpu::pinned::{AddressSpaceId, InMemoryExtentBacking, PinnedExtentTracker};
use rvisor_warden_gpu::snapshot::{
    CheckpointStorageMode, GpuSnapshotOrchestrator, MockCudaCheckpointDriver, MockCudaProcessState,
    MockSandboxProcessControl, SandboxProcessControl, SnapshotConfig,
    SnapshotError as GpuSnapshotError, TaskInfo,
};
use rvisor_warden_snapshot::{
    GpuSnapshotMeta, SavedClocks, SnapshotManifest, SnapshotMode, SnapshotParts,
};

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct UniqueTempDir {
    path: PathBuf,
}

impl UniqueTempDir {
    fn new(prefix: &str) -> Self {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-warden-{prefix}-{}-{seq}",
            std::process::id()
        ));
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
        guest_uuid: None,
        guest_pci: None,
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

fn build_manifest(parts: SnapshotParts, gpu_meta: Option<GpuSnapshotMeta>) -> SnapshotManifest {
    SnapshotManifest {
        format_version: 3,
        schema_epoch: 1,
        min_build: 1,
        arch: HostArch::X86_64,
        job_id: JobId::new(1, 13),
        parts,
        mode: SnapshotMode::Full,
        durable: true,
        family_id: 1,
        parent_manifest: None,
        sandbox_epoch: 1,
        saved_clocks: SavedClocks::default(),
        table_entries: Vec::new(),
        memory_tree_root: None,
        memory_spaces: Vec::new(),
        file_contents: Vec::new(),
        fs_roots: Vec::new(),
        gpu_meta,
        transient_secrets: None,
        live_tasks: Vec::new(),
        guest_cpu: None,
        guestfs_state: None,
        volume_mounts: Vec::new(),
    }
}

#[test]
fn live_gpu_snapshot_manifest_commit_resume_and_clone_with_uuid_remap() {
    const MIB: u64 = 1024 * 1024;
    let vram_size: u64 = 2 * MIB;
    let base_limit: u64 = 10 * MIB;
    let base_usage: u64 = 9 * MIB; // 9 + 2 = 11 MiB > 10 MiB base limit -> requires headroom!

    let tmp = UniqueTempDir::new("gpu-snap-e2e");
    let store = LocalDirStore::open(&tmp.path).unwrap();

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

    let mut backing = InMemoryExtentBacking::new();
    let mut pinned = PinnedExtentTracker::new();
    let dma_range = GuestRange::new(0x1000_0000, 4096);
    let dma_ext = backing.alloc_extent(AddressSpaceId(1), dma_range, vec![0x22; 4096], false);
    let _pin = pinned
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

    let mut vram_weights = vec![0u8; vram_size as usize];
    for (i, b) in vram_weights.iter_mut().enumerate() {
        *b = ((i * 29 + 13) & 0xFF) as u8;
    }

    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(100, src_uuid, vram_weights.clone(), Some(102));

    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
    let captured = capture_gpu_snapshot(
        &orch,
        &src_proxy,
        &pinned,
        &backing,
        &mut src_ctrl,
        &mut src_driver,
        None,
        &store,
    )
    .unwrap();

    assert_eq!(captured.meta.card_model, "NVIDIA H100 80GB HBM3");
    assert_eq!(captured.meta.driver_version, "580.65.06");
    assert_eq!(captured.meta.slice_profile, "");
    assert_eq!(captured.meta.gpu_memory_tree_root, None);
    let decoded_flags = decode_gpu_config_flags(captured.meta.config_flags).unwrap();
    assert!(!decoded_flags.custom_storage);
    assert!(!decoded_flags.has_extent_tree);
    assert!(!decoded_flags.has_mig_slice);
    assert_eq!(decoded_flags.pci_vendor_id, 0x10DE);
    assert_eq!(decoded_flags.pci_device_id, 0x2330);
    assert_eq!(decoded_flags.gpu_count, 1);

    // Commit full SnapshotManifest with SnapshotParts::ALL and verify GC refs.
    let manifest = build_manifest(SnapshotParts::ALL, Some(captured.meta.clone()));
    let env = manifest.to_envelope().unwrap();
    assert!(env.refs.contains(&captured.meta.driver_state_blob));
    let (manifest_id, _) = manifest.commit(&store).unwrap();
    let reloaded_manifest = SnapshotManifest::load(&store, &manifest_id).unwrap();
    assert_eq!(reloaded_manifest, manifest);

    // Resume live source sandbox (identity UUID, headroom dropped to 0, VRAM intact, gate open).
    let resume_report = resume_gpu_snapshot(
        &orch,
        &captured.image,
        &src_proxy,
        &mut src_ctrl,
        &mut src_driver,
        None,
    )
    .unwrap();
    assert_eq!(resume_report.remapping.map_uuid(src_uuid), Some(src_uuid));
    assert_eq!(resume_report.dropped_headroom_bytes, vram_size);
    assert_eq!(src_ctrl.memory_headroom_bytes(), 0);
    assert_eq!(src_proxy.gate().state(), GateState::Open);
    assert_eq!(
        src_driver.process_state(100),
        Some(MockCudaProcessState::Running)
    );
    assert_eq!(src_driver.process_gpu_uuid(100), Some(src_uuid));
    assert_eq!(src_driver.process_vram(100), Some(vram_weights.as_slice()));

    // Clone onto a SECOND GPU of the exact same model/PCI/driver with a DIFFERENT UUID!
    let dst_gpu = h100_gpu(1, 0x200, 0x77);
    let dst_uuid = dst_gpu.uuid;
    assert_ne!(src_uuid, dst_uuid);
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let mut dst_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    let mut dst_driver = MockCudaCheckpointDriver::new(true);

    let (restored_img, restore_report) = restore_gpu_from_manifest(
        &orch,
        &reloaded_manifest,
        &dst_proxy,
        &mut dst_ctrl,
        &mut dst_driver,
        None,
        &store,
    )
    .unwrap();

    assert_eq!(restored_img, captured.image);
    assert_eq!(restore_report.remapping.map_uuid(src_uuid), Some(dst_uuid));
    assert_eq!(restore_report.inherited_headroom_bytes, vram_size);
    assert_eq!(restore_report.dropped_headroom_bytes, vram_size);
    assert_eq!(dst_ctrl.memory_headroom_bytes(), 0);
    assert_eq!(dst_proxy.gate().state(), GateState::Open);
    assert_eq!(
        dst_driver.process_state(100),
        Some(MockCudaProcessState::Running)
    );
    assert_eq!(dst_driver.process_gpu_uuid(100), Some(dst_uuid));
    assert_eq!(dst_driver.process_vram(100), Some(vram_weights.as_slice()));
}

#[test]
fn pre_lock_refusal_for_uvm_mig_and_graphics_issues_zero_locks() {
    let store = MemoryStore::new();
    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());

    // Case 1: UVM allocation present.
    {
        let gpu = h100_gpu(0, 0x100, 0x11);
        let uuid = gpu.uuid;
        let proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![gpu.clone()]),
            vec![gpu],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let ctl = proxy.open_ctl(0).unwrap();
        let gpu0 = proxy.open_gpu(0, 0).unwrap();
        seed_checkpointable_vram(&proxy, 0xC100, 4096);
        proxy.with_object_tree_mut(|tree| {
            tree.alloc_object(
                RmClientHandle(0xC100),
                RmObjectHandle(0xC101),
                RmObjectHandle(0xC109),
                RmObjectKind::UvmAllocation { bytes: 4096 },
            )
            .unwrap();
        });

        let backing = InMemoryExtentBacking::new();
        let pinned = PinnedExtentTracker::new();
        let mut ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 1024 * 1024);
        ctrl.add_task(TaskInfo {
            tid: 100,
            tgid: 100,
            is_leader: true,
            open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
        });
        let mut driver = MockCudaCheckpointDriver::new(true);
        driver.register_process(100, uuid, vec![0xAA; 4096], Some(102));

        let err = capture_gpu_snapshot(
            &orch,
            &proxy,
            &pinned,
            &backing,
            &mut ctrl,
            &mut driver,
            None,
            &store,
        )
        .unwrap_err();

        match err {
            GpuSnapshotBridgeError::Gpu(GpuSnapshotError::NotCheckpointable(reasons)) => {
                assert!(
                    reasons
                        .iter()
                        .any(|r| matches!(r, NonCheckpointableReason::UvmAllocation { .. })),
                    "expected UvmAllocation reason, got {reasons:?}"
                );
            }
            other => panic!("expected NotCheckpointable for UVM, got {other:?}"),
        }
        assert_eq!(driver.lock_call_count, 0);
        assert_eq!(driver.checkpoint_call_count, 0);
        assert_eq!(proxy.gate().state(), GateState::Open);
        assert_eq!(
            driver.process_state(100),
            Some(MockCudaProcessState::Running)
        );
        assert!(!ctrl.is_world_stopped());
    }

    // Case 2: MIG slice assigned.
    {
        let mut gpu = h100_gpu(0, 0x100, 0x22);
        gpu.mig_slice = Some(MigSliceAssignment {
            gi_id: 1,
            ci_id: 0,
            gi_cap_minor: 1,
            ci_cap_minor: 2,
            slice_profile: "1g.10gb".into(),
            mig_uuid: GpuUuid([0x99; 16]),
            memory_bytes: 10 * 1024 * 1024 * 1024,
        });
        let uuid = gpu.uuid;
        let proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![gpu.clone()]),
            vec![gpu],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let ctl = proxy.open_ctl(0).unwrap();
        let gpu0 = proxy.open_gpu(0, 0).unwrap();
        seed_checkpointable_vram(&proxy, 0xC200, 4096);

        let backing = InMemoryExtentBacking::new();
        let pinned = PinnedExtentTracker::new();
        let mut ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 1024 * 1024);
        ctrl.add_task(TaskInfo {
            tid: 200,
            tgid: 200,
            is_leader: true,
            open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
        });
        let mut driver = MockCudaCheckpointDriver::new(true);
        driver.register_process(200, uuid, vec![0xBB; 4096], Some(202));

        let err = capture_gpu_snapshot(
            &orch,
            &proxy,
            &pinned,
            &backing,
            &mut ctrl,
            &mut driver,
            None,
            &store,
        )
        .unwrap_err();

        match err {
            GpuSnapshotBridgeError::Gpu(GpuSnapshotError::NotCheckpointable(reasons)) => {
                assert!(
                    reasons
                        .iter()
                        .any(|r| matches!(r, NonCheckpointableReason::MigSliceAssigned { .. })),
                    "expected MigSliceAssigned reason, got {reasons:?}"
                );
            }
            other => panic!("expected NotCheckpointable for MIG, got {other:?}"),
        }
        assert_eq!(driver.lock_call_count, 0);
        assert_eq!(driver.checkpoint_call_count, 0);
        assert_eq!(proxy.gate().state(), GateState::Open);
        assert_eq!(
            driver.process_state(200),
            Some(MockCudaProcessState::Running)
        );
        assert!(!ctrl.is_world_stopped());
    }

    // Case 3: Graphics context present.
    {
        let gpu = h100_gpu(0, 0x100, 0x33);
        let uuid = gpu.uuid;
        let proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![gpu.clone()]),
            vec![gpu],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let ctl = proxy.open_ctl(0).unwrap();
        let gpu0 = proxy.open_gpu(0, 0).unwrap();
        seed_checkpointable_vram(&proxy, 0xC300, 4096);
        proxy.with_object_tree_mut(|tree| {
            tree.alloc_object(
                RmClientHandle(0xC300),
                RmObjectHandle(0xC301),
                RmObjectHandle(0xC309),
                RmObjectKind::GraphicsContext,
            )
            .unwrap();
        });

        let backing = InMemoryExtentBacking::new();
        let pinned = PinnedExtentTracker::new();
        let mut ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 1024 * 1024);
        ctrl.add_task(TaskInfo {
            tid: 300,
            tgid: 300,
            is_leader: true,
            open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
        });
        let mut driver = MockCudaCheckpointDriver::new(true);
        driver.register_process(300, uuid, vec![0xCC; 4096], Some(302));

        let err = capture_gpu_snapshot(
            &orch,
            &proxy,
            &pinned,
            &backing,
            &mut ctrl,
            &mut driver,
            None,
            &store,
        )
        .unwrap_err();

        match err {
            GpuSnapshotBridgeError::Gpu(GpuSnapshotError::NotCheckpointable(reasons)) => {
                assert!(
                    reasons
                        .iter()
                        .any(|r| matches!(r, NonCheckpointableReason::GraphicsContext { .. })),
                    "expected GraphicsContext reason, got {reasons:?}"
                );
            }
            other => panic!("expected NotCheckpointable for GraphicsContext, got {other:?}"),
        }
        assert_eq!(driver.lock_call_count, 0);
        assert_eq!(driver.checkpoint_call_count, 0);
        assert_eq!(proxy.gate().state(), GateState::Open);
        assert_eq!(
            driver.process_state(300),
            Some(MockCudaProcessState::Running)
        );
        assert!(!ctrl.is_world_stopped());
    }
}

#[test]
fn custom_storage_mode_end_to_end_with_blob_store_sink_and_gc_reachability() {
    const MIB: u64 = 1024 * 1024;
    let vram_size: u64 = MIB;
    // Tight RAM limit: guest RAM cannot fit VRAM, proving CustomStorage charges 0 headroom!
    let base_limit: u64 = 2 * MIB;
    let base_usage: u64 = 2 * MIB;

    let tmp = UniqueTempDir::new("gpu-snap-custom-storage");
    let store = LocalDirStore::open(&tmp.path).unwrap();

    let src_gpu = h100_gpu(0, 0x100, 0x44);
    let src_uuid = src_gpu.uuid;
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    seed_checkpointable_vram(&src_proxy, 0xC400, vram_size);

    let backing = InMemoryExtentBacking::new();
    let pinned = PinnedExtentTracker::new();
    let mut src_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    src_ctrl.add_task(TaskInfo {
        tid: 400,
        tgid: 400,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });

    let mut vram_payload = vec![0u8; vram_size as usize];
    for (i, b) in vram_payload.iter_mut().enumerate() {
        *b = ((i * 17 + 3) & 0xFF) as u8;
    }

    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(400, src_uuid, vram_payload.clone(), Some(402));

    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig {
        storage_mode: CheckpointStorageMode::CustomStorage,
        ..SnapshotConfig::default()
    });
    let mut sink = BlobStoreCustomStorageSink::new(&store);

    let captured = capture_gpu_snapshot(
        &orch,
        &src_proxy,
        &pinned,
        &backing,
        &mut src_ctrl,
        &mut src_driver,
        Some(&mut sink),
        &store,
    )
    .unwrap();

    assert_eq!(captured.image.state.headroom_bytes, 0);
    assert_eq!(captured.image.state.guest_ram_checkpoint_bytes, 0);
    assert!(!captured.image.custom_storage_extents.is_empty());

    let tree_root = captured
        .meta
        .gpu_memory_tree_root
        .expect("CustomStorage must populate gpu_memory_tree_root");
    let decoded = decode_gpu_config_flags(captured.meta.config_flags).unwrap();
    assert!(decoded.custom_storage);
    assert!(decoded.has_extent_tree);

    // Commit manifest and check GC reachability graph:
    // manifest.refs -> {driver_state_blob, gpu_memory_tree_root}
    // gpu_memory_tree_root.refs -> every streamed GpuExtentRef::blob_id
    let manifest = build_manifest(SnapshotParts::ALL, Some(captured.meta.clone()));
    let env = manifest.to_envelope().unwrap();
    assert!(env.refs.contains(&captured.meta.driver_state_blob));
    assert!(env.refs.contains(&tree_root));

    let tree_refs = load_gpu_extent_tree(&store, &tree_root).unwrap();
    for ext in &captured.image.custom_storage_extents {
        assert!(
            tree_refs.contains(&ext.blob_id),
            "extent tree missing streamed blob {:?}",
            ext.blob_id
        );
        assert!(store.head(&ext.blob_id).unwrap().is_some());
    }

    let (manifest_id, _) = manifest.commit(&store).unwrap();
    let reloaded = SnapshotManifest::load(&store, &manifest_id).unwrap();

    // Restore onto a second GPU using BlobStoreCustomStorageSink with 0 headroom.
    let dst_gpu = h100_gpu(1, 0x200, 0x88);
    let dst_uuid = dst_gpu.uuid;
    let dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![dst_gpu.clone()]),
        vec![dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let mut dst_ctrl = MockSandboxProcessControl::new(base_limit, base_usage);
    let mut dst_driver = MockCudaCheckpointDriver::new(true);

    let (_img, report) = restore_gpu_from_manifest(
        &orch,
        &reloaded,
        &dst_proxy,
        &mut dst_ctrl,
        &mut dst_driver,
        Some(&sink),
        &store,
    )
    .unwrap();

    assert_eq!(report.inherited_headroom_bytes, 0);
    assert_eq!(report.dropped_headroom_bytes, 0);
    assert_eq!(report.remapping.map_uuid(src_uuid), Some(dst_uuid));
    assert_eq!(dst_driver.process_gpu_uuid(400), Some(dst_uuid));
    assert_eq!(dst_driver.process_vram(400), Some(vram_payload.as_slice()));
}

#[test]
fn hardware_mismatch_and_manifest_anti_tamper_rejection() {
    let store = MemoryStore::new();
    let src_gpu = h100_gpu(0, 0x100, 0x55);
    let src_uuid = src_gpu.uuid;
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    seed_checkpointable_vram(&src_proxy, 0xC500, 4096);

    let backing = InMemoryExtentBacking::new();
    let pinned = PinnedExtentTracker::new();
    let mut src_ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 1024 * 1024);
    src_ctrl.add_task(TaskInfo {
        tid: 500,
        tgid: 500,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    let mut src_driver = MockCudaCheckpointDriver::new(true);
    src_driver.register_process(500, src_uuid, vec![0xDE; 4096], Some(502));

    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
    let captured = capture_gpu_snapshot(
        &orch,
        &src_proxy,
        &pinned,
        &backing,
        &mut src_ctrl,
        &mut src_driver,
        None,
        &store,
    )
    .unwrap();
    let valid_manifest = build_manifest(SnapshotParts::ALL, Some(captured.meta.clone()));

    // 1. Hardware mismatch: wrong PCI vendor ID, wrong PCI device ID, wrong driver version.
    let mismatch_cases: Vec<(&str, HostGpuConfig)> = vec![
        ("wrong PCI vendor ID", {
            let mut g = h100_gpu(1, 0x200, 0x66);
            g.pci_vendor_id = 0x1002;
            g
        }),
        ("wrong PCI device ID", {
            let mut g = h100_gpu(1, 0x200, 0x66);
            g.pci_device_id = 0x2900;
            g
        }),
        ("wrong driver version", {
            let mut g = h100_gpu(1, 0x200, 0x66);
            g.driver_version = "580.99.00".into();
            g
        }),
    ];

    for (label, bad_gpu) in mismatch_cases {
        let dst_proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![bad_gpu.clone()]),
            vec![bad_gpu],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let mut dst_ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 1024 * 1024);
        let mut dst_driver = MockCudaCheckpointDriver::new(true);

        let err = restore_gpu_from_manifest(
            &orch,
            &valid_manifest,
            &dst_proxy,
            &mut dst_ctrl,
            &mut dst_driver,
            None,
            &store,
        )
        .unwrap_err();

        assert!(
            matches!(
                err,
                GpuSnapshotBridgeError::Gpu(GpuSnapshotError::HardwareMismatch { .. })
            ),
            "expected HardwareMismatch for {label}, got {err:?}"
        );
        assert_eq!(dst_driver.restore_call_count, 0);
        assert_eq!(dst_proxy.gate().state(), GateState::Open);
    }

    // 2. Tampered GpuSnapshotMeta fields -> ManifestMismatch.
    let mut bad_model = captured.meta.clone();
    bad_model.card_model = "NVIDIA A100".into();
    assert!(matches!(
        unpack_gpu_snapshot_meta(&bad_model, &store),
        Err(GpuSnapshotBridgeError::ManifestMismatch(_))
    ));

    let mut bad_driver = captured.meta.clone();
    bad_driver.driver_version = "570.00.00".into();
    assert!(matches!(
        unpack_gpu_snapshot_meta(&bad_driver, &store),
        Err(GpuSnapshotBridgeError::ManifestMismatch(_))
    ));

    let mut bad_flags = captured.meta.clone();
    bad_flags.config_flags = pack_gpu_config_flags(&captured.image).unwrap() ^ 1;
    assert!(matches!(
        unpack_gpu_snapshot_meta(&bad_flags, &store),
        Err(GpuSnapshotBridgeError::ManifestMismatch(_))
    ));

    // Unexpected gpu_memory_tree_root when image has no custom_storage_extents.
    let (dummy_blob, _) = store.put_data(b"dummy").unwrap();
    let dummy_env = IndexEnvelope::new(IndexKind::ExtentTreeNode, vec![dummy_blob], vec![0u8; 4]);
    let (dummy_root, _) = store.put_index(&dummy_env).unwrap();
    let mut unexpected_root = captured.meta.clone();
    unexpected_root.gpu_memory_tree_root = Some(dummy_root);
    assert!(matches!(
        unpack_gpu_snapshot_meta(&unexpected_root, &store),
        Err(GpuSnapshotBridgeError::ManifestMismatch(_))
    ));

    // Missing gpu_memory_tree_root when image HAS custom_storage_extents.
    {
        let orch_custom = GpuSnapshotOrchestrator::new(SnapshotConfig {
            storage_mode: CheckpointStorageMode::CustomStorage,
            ..SnapshotConfig::default()
        });
        let mut sink = BlobStoreCustomStorageSink::new(&store);
        let gpu2 = h100_gpu(0, 0x100, 0x56);
        let uuid2 = gpu2.uuid;
        let proxy2 = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![gpu2.clone()]),
            vec![gpu2],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let ctl2 = proxy2.open_ctl(0).unwrap();
        let gfd2 = proxy2.open_gpu(0, 0).unwrap();
        seed_checkpointable_vram(&proxy2, 0xC600, 4096);
        let mut ctrl2 = MockSandboxProcessControl::new(64 * 1024 * 1024, 1024 * 1024);
        ctrl2.add_task(TaskInfo {
            tid: 600,
            tgid: 600,
            is_leader: true,
            open_device_fds: vec![ctl2.guest_fd, gfd2.guest_fd],
        });
        let mut driver2 = MockCudaCheckpointDriver::new(true);
        driver2.register_process(600, uuid2, vec![0xEF; 4096], Some(602));

        let cap_custom = capture_gpu_snapshot(
            &orch_custom,
            &proxy2,
            &pinned,
            &backing,
            &mut ctrl2,
            &mut driver2,
            Some(&mut sink),
            &store,
        )
        .unwrap();
        let mut missing_root = cap_custom.meta.clone();
        missing_root.gpu_memory_tree_root = None;
        assert!(matches!(
            unpack_gpu_snapshot_meta(&missing_root, &store),
            Err(GpuSnapshotBridgeError::ManifestMismatch(_))
        ));

        // Tampered RVGE: extra unreferenced ref, altered tgid, altered gpu_uuid, altered byte_len.
        let orig_root = cap_custom
            .meta
            .gpu_memory_tree_root
            .expect("custom storage root");
        let orig_env = store.get_index(&orig_root).unwrap();

        let (extra_blob, _) = store.put_data(b"unreferenced-gc-pin").unwrap();
        let mut env_extra_ref = orig_env.clone();
        env_extra_ref.refs.push(extra_blob);
        let (bad_root_extra, _) = store.put_index(&env_extra_ref).unwrap();
        let mut meta_extra = cap_custom.meta.clone();
        meta_extra.gpu_memory_tree_root = Some(bad_root_extra);
        assert!(matches!(
            unpack_gpu_snapshot_meta(&meta_extra, &store),
            Err(GpuSnapshotBridgeError::Snapshot(
                rvisor_warden_snapshot::SnapshotError::InvalidExtentTree(_)
            ))
        ));

        // Header is 12 bytes, then per entry: ref_idx(4) + tgid(4) + uuid(16) + byte_len(8).
        for (label, offset) in [
            ("altered tgid", 12 + 4),
            ("altered gpu_uuid", 12 + 8),
            ("altered byte_len", 12 + 24),
        ] {
            let mut tampered_env = orig_env.clone();
            tampered_env.payload[offset] ^= 0x01;
            let (bad_root, _) = store.put_index(&tampered_env).unwrap();
            let mut tampered_meta = cap_custom.meta.clone();
            tampered_meta.gpu_memory_tree_root = Some(bad_root);
            assert!(
                matches!(
                    unpack_gpu_snapshot_meta(&tampered_meta, &store),
                    Err(GpuSnapshotBridgeError::ManifestMismatch(_))
                ),
                "expected ManifestMismatch for tampered RVGE ({label})"
            );
        }
    }

    // 3. Manifest missing SnapshotParts::GPU, missing SnapshotParts::MEMORY, or missing gpu_meta.
    let ok_dst_gpu = h100_gpu(1, 0x200, 0x66);
    let ok_dst_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![ok_dst_gpu.clone()]),
        vec![ok_dst_gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let mut ok_dst_ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 1024 * 1024);
    let mut ok_dst_driver = MockCudaCheckpointDriver::new(true);

    let no_gpu_part = build_manifest(SnapshotParts::FS_AND_MEMORY, None);
    assert!(matches!(
        restore_gpu_from_manifest(
            &orch,
            &no_gpu_part,
            &ok_dst_proxy,
            &mut ok_dst_ctrl,
            &mut ok_dst_driver,
            None,
            &store,
        ),
        Err(GpuSnapshotBridgeError::ManifestMismatch(_))
    ));

    let gpu_without_memory = build_manifest(SnapshotParts::GPU, Some(captured.meta.clone()));
    assert!(matches!(
        restore_gpu_from_manifest(
            &orch,
            &gpu_without_memory,
            &ok_dst_proxy,
            &mut ok_dst_ctrl,
            &mut ok_dst_driver,
            None,
            &store,
        ),
        Err(GpuSnapshotBridgeError::ManifestMismatch(_))
    ));

    let missing_gpu_meta = build_manifest(SnapshotParts::ALL, None);
    assert!(matches!(
        restore_gpu_from_manifest(
            &orch,
            &missing_gpu_meta,
            &ok_dst_proxy,
            &mut ok_dst_ctrl,
            &mut ok_dst_driver,
            None,
            &store,
        ),
        Err(GpuSnapshotBridgeError::ManifestMismatch(_))
    ));
}

/// Minimal BlobStore stub that always fails `put_data` to exercise
/// `capture_gpu_snapshot` pack-failure rollback paths.
struct FailingPutStore;

impl BlobStore for FailingPutStore {
    fn put(
        &self,
        _id: &rvisor_blob::BlobId,
        _bytes: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        Err(rvisor_blob::BlobError::Io(std::io::Error::other(
            "injected store write failure",
        )))
    }

    fn get(&self, id: &rvisor_blob::BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        Err(rvisor_blob::BlobError::NotFound(*id))
    }

    fn get_range(
        &self,
        id: &rvisor_blob::BlobId,
        _offset: u64,
        _len: usize,
    ) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        Err(rvisor_blob::BlobError::NotFound(*id))
    }

    fn head(
        &self,
        _id: &rvisor_blob::BlobId,
    ) -> Result<Option<rvisor_blob::BlobMeta>, rvisor_blob::BlobError> {
        Ok(None)
    }

    fn delete(
        &self,
        _id: &rvisor_blob::BlobId,
        _expected_version: Option<&str>,
    ) -> Result<bool, rvisor_blob::BlobError> {
        Ok(false)
    }

    fn list(
        &self,
        _class: Option<rvisor_blob::BlobClass>,
    ) -> Result<Vec<(rvisor_blob::BlobId, rvisor_blob::BlobMeta)>, rvisor_blob::BlobError> {
        Ok(Vec::new())
    }
}

/// Wrapper around `MockCudaCheckpointDriver` that forces `restore_process` to
/// fail so `capture_gpu_snapshot` surfaces `GpuSnapshotBridgeError::RollbackFailed`.
struct FailingResumeDriver {
    inner: MockCudaCheckpointDriver,
}

impl rvisor_warden_gpu::snapshot::CudaCheckpointDriver for FailingResumeDriver {
    fn uses_job_file_ipc(&self) -> bool {
        self.inner.uses_job_file_ipc()
    }

    fn lock_process(
        &mut self,
        tgid: u32,
        timeout: std::time::Duration,
    ) -> Result<(), rvisor_warden_gpu::snapshot::CudaDriverError> {
        self.inner.lock_process(tgid, timeout)
    }

    fn unlock_process(
        &mut self,
        tgid: u32,
    ) -> Result<(), rvisor_warden_gpu::snapshot::CudaDriverError> {
        self.inner.unlock_process(tgid)
    }

    fn get_restore_thread_id(
        &self,
        tgid: u32,
    ) -> Result<Option<u32>, rvisor_warden_gpu::snapshot::CudaDriverError> {
        self.inner.get_restore_thread_id(tgid)
    }

    fn checkpoint_process<'s>(
        &mut self,
        tgid: u32,
        mode: CheckpointStorageMode,
        process_ctrl: &mut dyn rvisor_warden_gpu::snapshot::SandboxProcessControl,
        custom_sink: Option<&mut (dyn rvisor_warden_gpu::snapshot::CustomStorageSink + 's)>,
    ) -> Result<
        rvisor_warden_gpu::snapshot::CheckpointArtifact,
        rvisor_warden_gpu::snapshot::CudaDriverError,
    > {
        self.inner
            .checkpoint_process(tgid, mode, process_ctrl, custom_sink)
    }

    fn restore_process<'s>(
        &mut self,
        tgid: u32,
        _artifact: &rvisor_warden_gpu::snapshot::CheckpointArtifact,
        _remapping: &rvisor_warden_gpu::snapshot::DeviceRemapping,
        _process_ctrl: &mut dyn rvisor_warden_gpu::snapshot::SandboxProcessControl,
        _custom_sink: Option<&(dyn rvisor_warden_gpu::snapshot::CustomStorageSink + 's)>,
    ) -> Result<(), rvisor_warden_gpu::snapshot::CudaDriverError> {
        Err(
            rvisor_warden_gpu::snapshot::CudaDriverError::OperationFailed {
                tgid,
                reason: "injected resume_source failure".into(),
            },
        )
    }
}

#[test]
fn capture_pack_failure_resumes_source_or_surfaces_rollback_failed() {
    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
    let backing = InMemoryExtentBacking::new();
    let pinned = PinnedExtentTracker::new();

    // Case 1: BlobStore fails, resume_source succeeds -> source is healthy & returns Snapshot error.
    {
        let gpu = h100_gpu(0, 0x100, 0x91);
        let uuid = gpu.uuid;
        let proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![gpu.clone()]),
            vec![gpu],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let ctl = proxy.open_ctl(0).unwrap();
        let gfd = proxy.open_gpu(0, 0).unwrap();
        seed_checkpointable_vram(&proxy, 0xC910, 4096);
        let mut ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 1024 * 1024);
        ctrl.add_task(TaskInfo {
            tid: 700,
            tgid: 700,
            is_leader: true,
            open_device_fds: vec![ctl.guest_fd, gfd.guest_fd],
        });
        let mut driver = MockCudaCheckpointDriver::new(true);
        driver.register_process(700, uuid, vec![0x42; 4096], Some(701));

        let err = capture_gpu_snapshot(
            &orch,
            &proxy,
            &pinned,
            &backing,
            &mut ctrl,
            &mut driver,
            None,
            &FailingPutStore,
        )
        .unwrap_err();
        assert!(
            matches!(err, GpuSnapshotBridgeError::Snapshot(_)),
            "expected Snapshot error after clean rollback, got {err:?}"
        );
        assert_eq!(
            driver.process_state(700),
            Some(MockCudaProcessState::Running)
        );
        assert_eq!(proxy.gate().state(), GateState::Open);
        assert_eq!(ctrl.memory_headroom_bytes(), 0);
        assert!(!ctrl.is_world_stopped());
    }

    // Case 2: BlobStore fails AND resume_source also fails -> surfaces RollbackFailed.
    {
        let gpu = h100_gpu(0, 0x100, 0x92);
        let uuid = gpu.uuid;
        let proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![gpu.clone()]),
            vec![gpu],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let ctl = proxy.open_ctl(0).unwrap();
        let gfd = proxy.open_gpu(0, 0).unwrap();
        seed_checkpointable_vram(&proxy, 0xC920, 4096);
        let mut ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 1024 * 1024);
        ctrl.add_task(TaskInfo {
            tid: 710,
            tgid: 710,
            is_leader: true,
            open_device_fds: vec![ctl.guest_fd, gfd.guest_fd],
        });
        let mut inner = MockCudaCheckpointDriver::new(true);
        inner.register_process(710, uuid, vec![0x43; 4096], Some(711));
        let mut driver = FailingResumeDriver { inner };

        let err = capture_gpu_snapshot(
            &orch,
            &proxy,
            &pinned,
            &backing,
            &mut ctrl,
            &mut driver,
            None,
            &FailingPutStore,
        )
        .unwrap_err();
        assert!(
            matches!(err, GpuSnapshotBridgeError::RollbackFailed { .. }),
            "expected RollbackFailed when resume_source fails after store error, got {err:?}"
        );
        assert_eq!(proxy.gate().state(), GateState::Armed);
        assert!(ctrl.is_world_stopped());
    }
}

#[test]
fn validate_control_snapshot_request_enforces_step13_invariants() {
    use rvisor_protocol::SnapshotParts as ProtoParts;
    use rvisor_warden::gpu_snapshot::{
        GpuActiveContextProbe, SnapshotValidationError,
        validate_control_snapshot_request_with_probe,
    };
    use rvisor_warden_control::error_codes;

    struct StaticProbe(bool);
    impl GpuActiveContextProbe for StaticProbe {
        fn has_active_cuda_context(&self) -> bool {
            self.0
        }
    }

    let proto_all = ProtoParts(ProtoParts::FS_AND_MEMORY.0 | ProtoParts::GPU.0);

    // Non-GPU sandbox: refuses GPU part, accepts non-GPU parts and image-only exports.
    assert!(
        validate_control_snapshot_request(false, None, ProtoParts::GPU)
            .unwrap_err()
            .message()
            .contains("GPU snapshot requested on a sandbox without GPUs")
    );
    assert!(
        validate_control_snapshot_request(false, None, proto_all)
            .unwrap_err()
            .message()
            .contains("GPU snapshot requested on a sandbox without GPUs")
    );
    assert_eq!(
        validate_control_snapshot_request(false, None, ProtoParts::FS_AND_MEMORY),
        Ok(())
    );
    assert_eq!(
        validate_control_snapshot_request(false, None, ProtoParts::FILESYSTEM),
        Ok(())
    );

    // GPU sandbox (Wave 4 opt-in GPU policy):
    // - Image-only (FILESYSTEM) is always allowed.
    assert_eq!(
        validate_control_snapshot_request(true, None, ProtoParts::FILESYSTEM),
        Ok(())
    );
    // - gpu=False with torn-down GPU state fails closed.
    assert!(
        validate_control_snapshot_request(true, None, ProtoParts::FS_AND_MEMORY)
            .unwrap_err()
            .message()
            .contains("GPU sandbox state is no longer live")
    );
    // - gpu=False pre-CUDA (active_cuda == false) succeeds!
    assert_eq!(
        validate_control_snapshot_request_with_probe(
            true,
            Some(&StaticProbe(false)),
            Some(Ok(())),
            ProtoParts::FS_AND_MEMORY,
        ),
        Ok(())
    );
    // - gpu=False with active CUDA context fails closed with ACTIVE_CUDA_CONTEXT (-18).
    let active_err = validate_control_snapshot_request_with_probe(
        true,
        Some(&StaticProbe(true)),
        Some(Ok(())),
        ProtoParts::FS_AND_MEMORY,
    )
    .unwrap_err();
    assert_eq!(active_err.error_code(), error_codes::ACTIVE_CUDA_CONTEXT);
    assert!(matches!(
        active_err,
        SnapshotValidationError::ActiveCudaContext(_)
    ));
    // - gpu=True requires MEMORY and FILESYSTEM and live checkpointable GPU state.
    assert!(
        validate_control_snapshot_request(true, None, ProtoParts::GPU)
            .unwrap_err()
            .message()
            .contains("GPU snapshot requires SnapshotParts::MEMORY")
    );
    assert!(
        validate_control_snapshot_request(
            true,
            None,
            ProtoParts(ProtoParts::MEMORY.0 | ProtoParts::GPU.0),
        )
        .unwrap_err()
        .message()
        .contains("GPU snapshot requires SnapshotParts::FILESYSTEM")
    );
    assert!(
        validate_control_snapshot_request(true, None, proto_all)
            .unwrap_err()
            .message()
            .contains("GPU sandbox state is no longer live")
    );
}

#[test]
fn validate_gpu_manifest_for_restore_enforces_pairing_tamper_and_hardware() {
    use rvisor_warden_gpu::sandbox::{SandboxDevices, SandboxGpus};

    let store = MemoryStore::new();
    let src_gpu = h100_gpu(0, 0x100, 0x31);
    let src_uuid = src_gpu.uuid;
    let src_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![src_gpu.clone()]),
        vec![src_gpu.clone()],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = src_proxy.open_ctl(0).unwrap();
    let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
    seed_checkpointable_vram(&src_proxy, 0xD100, 4096);
    let backing = InMemoryExtentBacking::new();
    let pinned = PinnedExtentTracker::new();
    let mut ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 1024 * 1024);
    ctrl.add_task(TaskInfo {
        tid: 800,
        tgid: 800,
        is_leader: true,
        open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
    });
    let mut driver = MockCudaCheckpointDriver::new(true);
    driver.register_process(800, src_uuid, vec![0x7A; 4096], Some(801));

    let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
    let captured = capture_gpu_snapshot(
        &orch,
        &src_proxy,
        &pinned,
        &backing,
        &mut ctrl,
        &mut driver,
        None,
        &store,
    )
    .unwrap();

    let non_gpu_manifest = build_manifest(SnapshotParts::MEMORY, None);
    let gpu_manifest = build_manifest(SnapshotParts::ALL, Some(captured.meta.clone()));
    let matching_target = SandboxGpus {
        broker: PathBuf::from("/tmp/unused.sock"),
        devices: SandboxDevices::Nvidia {
            driver: src_gpu.driver_version.clone(),
            dev_dir: "/dev".into(),
            driver_layer: None,
            gpus: vec![h100_gpu(1, 0x200, 0x99)],
        },
    };

    // 1. Non-GPU + non-GPU -> Ok(None).
    assert!(
        validate_gpu_manifest_for_restore(&non_gpu_manifest, None, &store)
            .unwrap()
            .is_none()
    );

    // 2. GPU sandbox + non-GPU manifest -> refused.
    let err = validate_gpu_manifest_for_restore(&non_gpu_manifest, Some(&matching_target), &store)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("manifest has no GPU snapshot metadata"),
        "unexpected error: {err}"
    );

    // 3. Non-GPU sandbox + GPU manifest -> refused.
    let err = validate_gpu_manifest_for_restore(&gpu_manifest, None, &store)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("manifest contains GPU snapshot metadata"),
        "unexpected error: {err}"
    );

    // 4. GPU sandbox + tampered GPU manifest -> refused.
    let mut bad_meta = captured.meta.clone();
    bad_meta.card_model = "NVIDIA A100".into();
    let tampered_manifest = build_manifest(SnapshotParts::ALL, Some(bad_meta));
    let err = validate_gpu_manifest_for_restore(&tampered_manifest, Some(&matching_target), &store)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("card_model mismatch"),
        "unexpected error: {err}"
    );

    // 5. GPU sandbox + hardware-mismatched target -> refused.
    let mut wrong_gpu = h100_gpu(1, 0x200, 0x99);
    wrong_gpu.pci_device_id = 0x2900;
    let mismatched_target = SandboxGpus {
        broker: PathBuf::from("/tmp/unused.sock"),
        devices: SandboxDevices::Nvidia {
            driver: wrong_gpu.driver_version.clone(),
            dev_dir: "/dev".into(),
            driver_layer: None,
            gpus: vec![wrong_gpu],
        },
    };
    let err = validate_gpu_manifest_for_restore(&gpu_manifest, Some(&mismatched_target), &store)
        .unwrap_err();
    assert_eq!(
        err.error_code(),
        rvisor_warden_control::error_codes::GPU_HARDWARE_MISMATCH
    );
    let err = err.to_string();
    assert!(err.contains("PCI ID mismatch"), "unexpected error: {err}");

    // 5b. Display-only model_name spelling difference with matching PCI IDs/driver -> accepted.
    let mut alt_model_gpu = h100_gpu(1, 0x200, 0x99);
    alt_model_gpu.model_name = "H100 80GB HBM3 (alt)".into();
    let alt_model_target = SandboxGpus {
        broker: PathBuf::from("/tmp/unused.sock"),
        devices: SandboxDevices::Nvidia {
            driver: alt_model_gpu.driver_version.clone(),
            dev_dir: "/dev".into(),
            driver_layer: None,
            gpus: vec![alt_model_gpu],
        },
    };
    let (alt_img, alt_remap) =
        validate_gpu_manifest_for_restore(&gpu_manifest, Some(&alt_model_target), &store)
            .unwrap()
            .expect("expected decoded GPU image");
    assert_eq!(alt_img, captured.image);
    assert_eq!(
        alt_remap.map_uuid(src_uuid),
        Some(h100_gpu(1, 0x200, 0x99).uuid)
    );

    // 6. GPU sandbox + matching target -> Ok(Some((image, remapping))).
    let (img, remap) =
        validate_gpu_manifest_for_restore(&gpu_manifest, Some(&matching_target), &store)
            .unwrap()
            .expect("expected decoded GPU image");
    assert_eq!(img, captured.image);
    assert_eq!(
        remap.map_uuid(src_uuid),
        Some(h100_gpu(1, 0x200, 0x99).uuid)
    );
}

#[cfg(target_os = "linux")]
mod linux_fs_guard_tests {
    use std::process::Command;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_kernel_abi::errno::Errno;
    use rvisor_kernel_core::kind::FileContent;
    use rvisor_kernel_fs::{FileContentHost, OpenFlags};
    use rvisor_kernel_mm::FileBacking;
    use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
    use rvisor_kernel_task::TaskTables;
    use rvisor_warden::fs_mount::{SandboxFs, SandboxFsConfig};
    use rvisor_warden::runtime::ensure_host_initialized;
    use rvisor_warden_gpu::sandbox::GpuFlags;
    use rvisor_warden_gpuio::{BrokerServer, FnExecutor, parse_cli_args};
    use rvisor_warden_snapshot::SnapshotParts;

    use super::UniqueTempDir;

    const CARD_INFO_SIZE: usize = 72;
    const ENOTTY: i32 = 25;

    struct NoopContentHost;
    impl FileContentHost for NoopContentHost {
        fn create_file_content(
            &self,
            _thread: &RegisteredThread,
            _size: u64,
            _backing: Option<Arc<dyn FileBacking>>,
        ) -> Result<Handle<FileContent>, Errno> {
            Err(Errno::ENOSYS)
        }
        fn read_file(
            &self,
            _fc: Handle<FileContent>,
            _offset: u64,
            _dst: &mut [u8],
        ) -> Result<usize, Errno> {
            Err(Errno::ENOSYS)
        }
        fn write_file(
            &self,
            _fc: Handle<FileContent>,
            _offset: u64,
            _src: &[u8],
        ) -> Result<usize, Errno> {
            Err(Errno::ENOSYS)
        }
        fn truncate_file(&self, _fc: Handle<FileContent>, _new_size: u64) -> Result<(), Errno> {
            Err(Errno::ENOSYS)
        }
        fn file_size(&self, _fc: Handle<FileContent>) -> Result<u64, Errno> {
            Err(Errno::ENOSYS)
        }
        fn is_page_dirty_writable(&self, _fc: Handle<FileContent>, _file_page: u64) -> bool {
            false
        }
        fn has_dirty_pages(&self, _fc: Handle<FileContent>) -> bool {
            false
        }
        fn resident_page_runs(
            &self,
            _fc: Handle<FileContent>,
        ) -> Result<Vec<(u64, u64, bool)>, Errno> {
            Ok(Vec::new())
        }
        fn destroy_file_content(
            &self,
            _thread: &RegisteredThread,
            _fc: Handle<FileContent>,
        ) -> Result<(), Errno> {
            Ok(())
        }
        fn release_file_content(&self, _thread: &RegisteredThread, _fc: Handle<FileContent>) {}
    }

    fn standin_card_info(fd: i32, request: u64, block: &mut [u8]) -> Result<i32, i32> {
        let node = std::fs::read_link(format!("/proc/self/fd/{fd}")).map_err(|_| ENOTTY)?;
        let card_info = (3 << 30) | ((32 * CARD_INFO_SIZE as u64) << 16) | (0x46 << 8) | 0xC8;
        if !node.ends_with("nvidiactl") {
            return Err(ENOTTY);
        }
        if request != card_info {
            return rvisor_warden_gpu::sandbox::standin_uuid_check(
                request,
                block,
                0x300,
                "GPU-0a0b0c0d-0e0f-1011-1213-141516171819",
            );
        }
        if block.len() != 32 * CARD_INFO_SIZE {
            return Err(ENOTTY);
        }
        block.fill(0);
        let e = &mut block[0..CARD_INFO_SIZE];
        e[0] = 1;
        e[8] = 3;
        e[12..14].copy_from_slice(&0x10DEu16.to_le_bytes());
        e[14..16].copy_from_slice(&0x2330u16.to_le_bytes());
        e[16..20].copy_from_slice(&0x300u32.to_le_bytes());
        e[20..22].copy_from_slice(&43u16.to_le_bytes());
        e[48..56].copy_from_slice(&(80u64 << 30).to_le_bytes());
        e[56..60].copy_from_slice(&3u32.to_le_bytes());
        e[60..65].copy_from_slice(b"nvhst");
        Ok(0)
    }

    #[test]
    fn fs_snapshot_guard_refuses_open_gpu_device_fds_even_with_gpu_part() {
        let _ = ensure_host_initialized();
        let tmp = UniqueTempDir::new("gpu-fs-guard");
        let dev_dir = tmp.path.join("dev");
        std::fs::create_dir_all(&dev_dir).unwrap();
        for name in ["nvidiactl", "nvidia-uvm", "nvidia3"] {
            let status = Command::new("mkfifo")
                .arg(dev_dir.join(name))
                .status()
                .unwrap();
            assert!(status.success(), "mkfifo {name}");
        }
        let sock = tmp.path.join("gpuio.sock");
        let opts = parse_cli_args([
            "--socket",
            sock.to_str().unwrap(),
            "--arena-size",
            "4194304",
            "--workers",
            "2",
            "--allow-prefix",
            dev_dir.to_str().unwrap(),
        ])
        .unwrap()
        .unwrap();
        let server =
            BrokerServer::bind_with_executor(opts.config, Arc::new(FnExecutor(standin_card_info)))
                .expect("bind stand-in broker");
        let broker_thread = thread::spawn(move || server.run());

        let deadline = Instant::now() + Duration::from_secs(5);
        while !sock.exists() {
            assert!(Instant::now() < deadline, "broker socket did not appear");
            thread::sleep(Duration::from_millis(5));
        }

        let mut flags = GpuFlags::default();
        flags
            .set("--gpu-broker", sock.to_str().unwrap().into())
            .unwrap();
        flags.set("--nvidia-driver", "580.196.11".into()).unwrap();
        flags
            .set("--nvidia-dev-dir", dev_dir.to_str().unwrap().into())
            .unwrap();
        flags
            .set(
                "--nvidia-gpu",
                "minor=3,id=0x300,uuid=GPU-0a0b0c0d-0e0f-1011-1213-141516171819,pci=0000:03:00.0,pci-id=10de:2330".into(),
            )
            .unwrap();
        let gpus = flags.resolve().unwrap().unwrap();

        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let thread = quiescence.register();
        let fs_cfg = SandboxFsConfig {
            gpus: Some(gpus),
            ..SandboxFsConfig::default()
        };
        let sandbox_fs =
            SandboxFs::build(&thread, &tasks, Arc::new(NoopContentHost), fs_cfg).unwrap();
        let guard = sandbox_fs.snapshot_guard();

        let gpu_and_mem = SnapshotParts(SnapshotParts::GPU.0 | SnapshotParts::MEMORY.0);

        // Baseline: both check() and check_for_parts(GPU | MEMORY) pass.
        guard.check().unwrap();
        guard.check_for_parts(gpu_and_mem).unwrap();

        // Open registered GPU device nodes (/dev/nvidiactl and /dev/nvidia0).
        let fd_ctl = sandbox_fs
            .vfs()
            .open(
                &thread,
                sandbox_fs.fs_ctx(),
                sandbox_fs.fd_table(),
                b"/dev/nvidiactl",
                OpenFlags::RDWR,
                0,
            )
            .unwrap();
        let fd_gpu0 = sandbox_fs
            .vfs()
            .open(
                &thread,
                sandbox_fs.fs_ctx(),
                sandbox_fs.fd_table(),
                b"/dev/nvidia0",
                OpenFlags::RDWR,
                0,
            )
            .unwrap();

        // Non-GPU and GPU snapshots MUST refuse open GPU device FDs (a checkpointed
        // CUDA process holds none after `rvisor-gpu-checkpoint quiesce`).
        assert!(guard.check().is_err());
        assert!(guard.check_for_parts(SnapshotParts::MEMORY).is_err());
        assert!(
            guard.check_for_parts(gpu_and_mem).is_err(),
            "open GPU device FDs must be refused even under SnapshotParts::GPU"
        );

        // Opening a regular file in /tmp MUST STILL be refused even with SnapshotParts::GPU!
        let fd_tmp = sandbox_fs
            .vfs()
            .open(
                &thread,
                sandbox_fs.fs_ctx(),
                sandbox_fs.fd_table(),
                b"/tmp/foo",
                OpenFlags::RDWR | OpenFlags::CREAT,
                0o644,
            )
            .unwrap();
        assert!(
            guard.check_for_parts(gpu_and_mem).is_err(),
            "regular /tmp file must be refused even under SnapshotParts::GPU"
        );
        sandbox_fs
            .vfs()
            .close(&thread, sandbox_fs.fd_table(), fd_tmp)
            .unwrap();
        sandbox_fs
            .vfs()
            .unlink(&thread, sandbox_fs.fs_ctx(), b"/tmp/foo")
            .unwrap();

        // Opening a non-GPU device (/dev/null) MUST STILL be refused even with SnapshotParts::GPU!
        let fd_null = sandbox_fs
            .vfs()
            .open(
                &thread,
                sandbox_fs.fs_ctx(),
                sandbox_fs.fd_table(),
                b"/dev/null",
                OpenFlags::RDWR,
                0,
            )
            .unwrap();
        assert!(
            guard.check_for_parts(gpu_and_mem).is_err(),
            "non-GPU /dev/null must be refused even under SnapshotParts::GPU"
        );
        sandbox_fs
            .vfs()
            .close(&thread, sandbox_fs.fd_table(), fd_null)
            .unwrap();

        // Still refused while GPU device FDs remain open.
        assert!(guard.check_for_parts(gpu_and_mem).is_err());

        sandbox_fs
            .vfs()
            .close(&thread, sandbox_fs.fd_table(), fd_gpu0)
            .unwrap();
        sandbox_fs
            .vfs()
            .close(&thread, sandbox_fs.fd_table(), fd_ctl)
            .unwrap();

        // Once all GPU device FDs are closed, GPU snapshot passes again.
        guard.check_for_parts(gpu_and_mem).unwrap();

        // Also verify a non-GPU SandboxFs (gpu_file_kind == None) fails closed on
        // /dev/null even when SnapshotParts::GPU is set.
        let non_gpu_q = QuiescenceDomain::new();
        let non_gpu_tasks = Arc::new(TaskTables::new(Arc::clone(&non_gpu_q)).unwrap());
        let non_gpu_thread = non_gpu_q.register();
        let non_gpu_fs = SandboxFs::build(
            &non_gpu_thread,
            &non_gpu_tasks,
            Arc::new(NoopContentHost),
            SandboxFsConfig::default(),
        )
        .unwrap();
        let non_gpu_guard = non_gpu_fs.snapshot_guard();
        let non_gpu_null = non_gpu_fs
            .vfs()
            .open(
                &non_gpu_thread,
                non_gpu_fs.fs_ctx(),
                non_gpu_fs.fd_table(),
                b"/dev/null",
                OpenFlags::RDWR,
                0,
            )
            .unwrap();
        assert!(
            non_gpu_guard.check_for_parts(gpu_and_mem).is_err(),
            "non-GPU SandboxFs must refuse open /dev/null even under SnapshotParts::GPU"
        );
        non_gpu_fs
            .vfs()
            .close(&non_gpu_thread, non_gpu_fs.fd_table(), non_gpu_null)
            .unwrap();
        non_gpu_fs.teardown(&non_gpu_thread);
        drop(sandbox_fs);
        drop(thread);
        let _ = broker_thread.join();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux_x86_64_control_socket_tests {
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, OnceLock, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
    use rvisor_protocol::{
        Attempt, BlobId, ExitReason, FrameHeader, JobId, PlacementEpoch, RuntimeControlMessage,
        RuntimeSnapshot, RuntimeStartColdBoot, RuntimeStartFromManifest, RuntimeTerminate,
        SnapshotMode, SnapshotParts as ProtoParts, SpawnMode,
    };
    use rvisor_warden::gpu_snapshot::capture_gpu_snapshot;
    use rvisor_warden_gpu::nvidia::{MockNvidiaBroker, NvidiaProxy};
    use rvisor_warden_gpu::passthrough::CapabilityMask;
    use rvisor_warden_gpu::pinned::{InMemoryExtentBacking, PinnedExtentTracker};
    use rvisor_warden_gpu::snapshot::{
        GpuSnapshotOrchestrator, MockCudaCheckpointDriver, MockSandboxProcessControl,
        SnapshotConfig, TaskInfo,
    };
    use rvisor_warden_gpuio::{BrokerServer, FnExecutor, parse_cli_args};
    use rvisor_warden_snapshot::SnapshotParts;

    use super::{UniqueTempDir, build_manifest, h100_gpu, seed_checkpointable_vram};

    const TIMEOUT: Duration = Duration::from_secs(60);
    const BROKER_ENV: &str = "RVISOR_WARDEN_GPU_SNAP_BROKER";
    const ARG_SEP: char = '\x1f';
    const DRIVER: &str = "580.196.11";
    const UUID: &str = "GPU-0a0b0c0d-0e0f-1011-1213-141516171819";
    const CARD_INFO_SIZE: usize = 72;
    const ENOTTY: i32 = 25;

    struct ChildGuard(Option<Child>);

    impl ChildGuard {
        fn wait_timeout(&mut self, timeout: Duration) -> ExitStatus {
            let deadline = Instant::now() + timeout;
            let child = self.0.as_mut().expect("child running");
            loop {
                if let Some(status) = child.try_wait().expect("try_wait") {
                    self.0 = None;
                    return status;
                }
                assert!(
                    Instant::now() < deadline,
                    "child timed out after {timeout:?}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[test]
    fn subproc_gpu_snapshot_broker() {
        let Ok(_kind) = std::env::var(BROKER_ENV) else {
            return;
        };
        let args = std::env::var(format!("{BROKER_ENV}_ARGS")).unwrap();
        let args: Vec<&str> = args.split(ARG_SEP).collect();
        let opts = parse_cli_args(args).unwrap().unwrap();
        let server =
            BrokerServer::bind_with_executor(opts.config, Arc::new(FnExecutor(standin_driver)))
                .expect("bind stand-in broker");
        println!("READY stand-in");
        server.run().expect("stand-in broker run");
        std::process::exit(0);
    }

    fn standin_driver(fd: i32, request: u64, block: &mut [u8]) -> Result<i32, i32> {
        let node = fs::read_link(format!("/proc/self/fd/{fd}")).map_err(|_| ENOTTY)?;
        let card_info = (3 << 30) | ((32 * CARD_INFO_SIZE as u64) << 16) | (0x46 << 8) | 0xC8;
        if !node.ends_with("nvidiactl") {
            return Err(ENOTTY);
        }
        if request != card_info {
            return rvisor_warden_gpu::sandbox::standin_uuid_check(request, block, 0x300, UUID);
        }
        if block.len() != 32 * CARD_INFO_SIZE {
            return Err(ENOTTY);
        }
        block.fill(0);
        let e = &mut block[0..CARD_INFO_SIZE];
        e[0] = 1;
        e[8] = 3;
        e[12..14].copy_from_slice(&0x10DEu16.to_le_bytes());
        e[14..16].copy_from_slice(&0x2330u16.to_le_bytes());
        e[16..20].copy_from_slice(&0x300u32.to_le_bytes());
        e[20..22].copy_from_slice(&43u16.to_le_bytes());
        e[48..56].copy_from_slice(&(80u64 << 30).to_le_bytes());
        e[56..60].copy_from_slice(&3u32.to_le_bytes());
        e[60..65].copy_from_slice(b"nvhst");
        Ok(0)
    }

    struct Broker {
        child: ChildGuard,
        socket: PathBuf,
    }

    impl Broker {
        fn spawn(socket: PathBuf, allow: &Path) -> Self {
            let args = [
                "--socket",
                socket.to_str().unwrap(),
                "--arena-size",
                "4194304",
                "--workers",
                "2",
                "--allow-prefix",
                allow.to_str().unwrap(),
            ]
            .join(&ARG_SEP.to_string());
            let child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "linux_x86_64_control_socket_tests::subproc_gpu_snapshot_broker",
                    "--nocapture",
                    "--quiet",
                ])
                .env(BROKER_ENV, "standin")
                .env(format!("{BROKER_ENV}_ARGS"), args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn broker");
            let mut child = ChildGuard(Some(child));
            let stdout = child.0.as_mut().unwrap().stdout.take().unwrap();
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if line.starts_with("READY") {
                        let _ = tx.send(());
                    }
                }
            });
            rx.recv_timeout(TIMEOUT)
                .expect("broker never printed READY");
            Self { child, socket }
        }

        fn wait_exit(mut self) -> ExitStatus {
            self.child.wait_timeout(Duration::from_secs(10))
        }
    }

    fn guest_elf() -> &'static Path {
        static ELF: OnceLock<PathBuf> = OnceLock::new();
        ELF.get_or_init(|| {
            static BUILD_SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
            let out = dir.join("gpu_probe_snap");
            let seq = BUILD_SEQ.fetch_add(1, Ordering::Relaxed);
            let build_dir = UniqueTempDir {
                path: dir.join(format!("gpu_probe_snap_build.{}.{seq}", std::process::id())),
            };
            fs::create_dir_all(&build_dir.path).expect("create probe build dir");
            let partial = build_dir.path.join("gpu_probe_snap");
            let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/guests/gpu_probe.rs");
            let child = Command::new("rustc")
                .args(["--edition=2024", "--target", "x86_64-unknown-linux-musl"])
                .args(["-C", "linker=rust-lld", "-C", "target-feature=+crt-static"])
                .args(["-C", "relocation-model=static", "-O", "-o"])
                .arg(&partial)
                .arg(&src)
                .stdin(Stdio::null())
                .spawn()
                .expect("spawn rustc for GPU probe guest");
            let status = ChildGuard(Some(child)).wait_timeout(Duration::from_secs(120));
            assert!(
                status.success(),
                "rustc failed building the probe: {status}"
            );
            if let Err(err) = fs::rename(&partial, &out)
                && err.kind() != std::io::ErrorKind::AlreadyExists
            {
                panic!("install the probe: {err}");
            }
            out
        })
    }

    fn standin_dev(tmp: &UniqueTempDir) -> PathBuf {
        let dev = tmp.path.join("dev");
        fs::create_dir_all(&dev).unwrap();
        for name in ["nvidiactl", "nvidia-uvm", "nvidia3"] {
            let status = Command::new("mkfifo").arg(dev.join(name)).status().unwrap();
            assert!(status.success(), "mkfifo {name}");
        }
        dev
    }

    fn control_warden(
        tmp: &UniqueTempDir,
        extra: &[&str],
    ) -> (ChildGuard, UnixStream, mpsc::Receiver<String>) {
        let sock = tmp.path.join("control.sock");
        let blobs = tmp.path.join("blobs");
        let journal = tmp.path.join("exit.journal");
        fs::create_dir_all(&blobs).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"));
        cmd.args([
            "--control-socket",
            sock.to_str().unwrap(),
            "--blob-dir",
            blobs.to_str().unwrap(),
            "--exit-journal",
            journal.to_str().unwrap(),
        ])
        .args(extra)
        .env_remove("RVISOR_PLATFORM")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
        let mut guard = ChildGuard(Some(cmd.spawn().expect("spawn control warden")));
        let stdout = guard.0.as_mut().unwrap().stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let conn = loop {
            match UnixStream::connect(&sock) {
                Ok(stream) => break stream,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Err(err) => panic!("connect to warden control socket: {err}"),
            }
        };
        conn.set_read_timeout(Some(TIMEOUT)).unwrap();
        (guard, conn, rx)
    }

    fn read_frame(stream: &mut UnixStream) -> RuntimeControlMessage {
        let mut hdr = [0u8; FrameHeader::WIRE_LEN];
        stream.read_exact(&mut hdr).expect("read frame header");
        let len = FrameHeader::decode(&hdr)
            .expect("decode frame header")
            .payload_len as usize;
        let mut full = hdr.to_vec();
        full.resize(FrameHeader::WIRE_LEN + len, 0);
        stream
            .read_exact(&mut full[FrameHeader::WIRE_LEN..])
            .expect("read frame payload");
        RuntimeControlMessage::decode_frame(&full)
            .expect("decode control message")
            .1
    }

    fn lines_until(rx: &mpsc::Receiver<String>, marker: &str) -> Vec<String> {
        let mut out = Vec::new();
        let deadline = Instant::now() + TIMEOUT;
        while let Ok(line) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            let done = line == marker;
            out.push(line);
            if done {
                return out;
            }
        }
        panic!("guest never printed `{marker}`; saw {out:?}");
    }

    #[test]
    fn control_socket_gpu_snapshot_policy_and_mig_pre_lock_refusal() {
        let tmp = UniqueTempDir::new("ctrl-gpu-snap-mig");
        let dev = standin_dev(&tmp);
        let broker = Broker::spawn(tmp.path.join("gpuio.sock"), &dev);
        let store = LocalDirStore::open(tmp.path.join("blobs")).unwrap();
        let (image, _) = store.put_data(&fs::read(guest_elf()).unwrap()).unwrap();
        let (spec_blob, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image,
                argv: vec!["/gpu_probe".into(), "nvidia-hold".into()],
                env: vec![],
                tty: false,
                options: Default::default(),
            })
            .unwrap();

        let mig_gpu = format!(
            "minor=3,id=0x300,uuid={UUID},pci=0000:03:00.0,pci-id=10de:2330,vram=10737418240,model=NVIDIA H100 80GB HBM3,mig=1:0"
        );
        let flags = [
            "--gpu-broker",
            broker.socket.to_str().unwrap(),
            "--nvidia-driver",
            DRIVER,
            "--nvidia-dev-dir",
            dev.to_str().unwrap(),
            "--nvidia-gpu",
            &mig_gpu,
        ];
        let (mut guard, mut conn, lines) = control_warden(&tmp, &flags);

        let start = RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id: JobId::new(9, 1),
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: 60_000,
        });
        conn.write_all(&start.encode_frame(1).unwrap()).unwrap();
        assert_eq!(read_frame(&mut conn), RuntimeControlMessage::Ready);
        let _ = lines_until(&lines, "held");

        // 1. Wave 4 opt-in GPU snapshot policy: `gpu=False` (`FS_AND_MEMORY`) on a GPU
        //    sandbox with NO active CUDA context (`nvidia-hold` closed its GPU FDs)
        //    commits cleanly as a CPU-only snapshot without `SnapshotParts::GPU`.
        let req1 = RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: ProtoParts::FS_AND_MEMORY,
        });
        conn.write_all(&req1.encode_frame(2).unwrap()).unwrap();
        match read_frame(&mut conn) {
            RuntimeControlMessage::SnapshotCommitted(committed) => {
                assert_eq!(
                    committed.captured_parts,
                    ProtoParts::FS_AND_MEMORY,
                    "pre-CUDA opt-in snapshot must capture FS_AND_MEMORY without GPU"
                );
            }
            other => panic!("expected SnapshotCommitted for pre-CUDA gpu=False, got {other:?}"),
        }

        // 2. Snapshot with GPU but without MEMORY -> refused at wire encoding (and by validate_control_snapshot_request).
        let req2 = RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: ProtoParts(ProtoParts::FILESYSTEM.0 | ProtoParts::GPU.0),
        });
        assert!(
            req2.encode_frame(3).is_err(),
            "wire protocol must reject SnapshotParts::GPU without SnapshotParts::MEMORY"
        );

        // 3. Snapshot with GPU | MEMORY on MIG-configured sandbox -> pre-lock NotCheckpointable!
        let req3 = RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: ProtoParts(ProtoParts::FS_AND_MEMORY.0 | ProtoParts::GPU.0),
        });
        conn.write_all(&req3.encode_frame(3).unwrap()).unwrap();
        match read_frame(&mut conn) {
            RuntimeControlMessage::Error { message, .. } => {
                assert!(message.contains("NotCheckpointable"), "{message}");
                assert!(message.contains("MIG slice"), "{message}");
            }
            other => panic!("expected NotCheckpointable Error, got {other:?}"),
        }

        // Guest must still be running cleanly and respond to Terminate.
        let kill = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 });
        conn.write_all(&kill.encode_frame(4).unwrap()).unwrap();
        let exit = loop {
            if let RuntimeControlMessage::Exited(rec) = read_frame(&mut conn) {
                break rec.reason;
            }
        };
        assert_eq!(exit, ExitReason::Killed);
        drop(conn);
        assert!(guard.wait_timeout(Duration::from_secs(10)).success());
        assert!(broker.wait_exit().success());
    }

    #[test]
    fn control_socket_gpu_snapshot_refuses_non_gpu_when_cuda_active() {
        let tmp = UniqueTempDir::new("ctrl-gpu-snap-active-cuda");
        let dev = standin_dev(&tmp);
        let broker = Broker::spawn(tmp.path.join("gpuio.sock"), &dev);
        let store = LocalDirStore::open(tmp.path.join("blobs")).unwrap();
        let (image, _) = store.put_data(&fs::read(guest_elf()).unwrap()).unwrap();
        let (spec_blob, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image,
                argv: vec!["/gpu_probe".into(), "nvidia-hold-uvm".into()],
                env: vec![],
                tty: false,
                options: Default::default(),
            })
            .unwrap();

        let gpu = format!(
            "minor=3,id=0x300,uuid={UUID},pci=0000:03:00.0,pci-id=10de:2330,vram=10737418240,model=NVIDIA H100 80GB HBM3"
        );
        let flags = [
            "--gpu-broker",
            broker.socket.to_str().unwrap(),
            "--nvidia-driver",
            DRIVER,
            "--nvidia-dev-dir",
            dev.to_str().unwrap(),
            "--nvidia-gpu",
            &gpu,
        ];
        let (mut guard, mut conn, lines) = control_warden(&tmp, &flags);

        let start = RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id: JobId::new(9, 2),
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: 60_000,
        });
        conn.write_all(&start.encode_frame(1).unwrap()).unwrap();
        assert_eq!(read_frame(&mut conn), RuntimeControlMessage::Ready);
        let _ = lines_until(&lines, "held");

        // Wave 4 opt-in GPU snapshot policy: `gpu=False` (`FS_AND_MEMORY`) while
        // `/dev/nvidia-uvm` is open (`has_active_cuda_context() == true`) MUST fail
        // closed with `ACTIVE_CUDA_CONTEXT` (`-18`, HTTP 409 Conflict).
        let req = RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: ProtoParts::FS_AND_MEMORY,
        });
        conn.write_all(&req.encode_frame(2).unwrap()).unwrap();
        match read_frame(&mut conn) {
            RuntimeControlMessage::Error { code, message } => {
                assert_eq!(
                    code,
                    rvisor_warden_control::error_codes::ACTIVE_CUDA_CONTEXT,
                    "active-CUDA gpu=False snapshot must fail closed with ACTIVE_CUDA_CONTEXT: {message}"
                );
                assert!(message.contains("active CUDA context"), "{message}");
            }
            other => panic!("expected ACTIVE_CUDA_CONTEXT Error, got {other:?}"),
        }

        // Guest must still be running cleanly and respond to Terminate.
        let kill = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 });
        conn.write_all(&kill.encode_frame(3).unwrap()).unwrap();
        let exit = loop {
            if let RuntimeControlMessage::Exited(rec) = read_frame(&mut conn) {
                break rec.reason;
            }
        };
        assert_eq!(exit, ExitReason::Killed);
        drop(conn);
        assert!(guard.wait_timeout(Duration::from_secs(10)).success());
        assert!(broker.wait_exit().success());
    }

    #[test]
    fn control_socket_start_from_manifest_gpu_validation() {
        let tmp = UniqueTempDir::new("ctrl-gpu-manifest-val");
        let store = LocalDirStore::open(tmp.path.join("blobs")).unwrap();

        // Build a valid GPU snapshot manifest + tampered GPU manifest + non-GPU manifest.
        let mut src_gpu = h100_gpu(3, 0x300, 0x42);
        src_gpu.driver_version = DRIVER.into();
        let src_uuid = src_gpu.uuid;
        let src_proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![src_gpu.clone()]),
            vec![src_gpu],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let ctl = src_proxy.open_ctl(0).unwrap();
        let gfd = src_proxy.open_gpu(0, 0).unwrap();
        seed_checkpointable_vram(&src_proxy, 0xE100, 4096);
        let backing = InMemoryExtentBacking::new();
        let pinned = PinnedExtentTracker::new();
        let mut ctrl = MockSandboxProcessControl::new(64 * 1024 * 1024, 1024 * 1024);
        ctrl.add_task(TaskInfo {
            tid: 900,
            tgid: 900,
            is_leader: true,
            open_device_fds: vec![ctl.guest_fd, gfd.guest_fd],
        });
        let mut driver = MockCudaCheckpointDriver::new(true);
        driver.register_process(900, src_uuid, vec![0x55; 4096], Some(901));

        let orch = GpuSnapshotOrchestrator::new(SnapshotConfig::default());
        let captured = capture_gpu_snapshot(
            &orch,
            &src_proxy,
            &pinned,
            &backing,
            &mut ctrl,
            &mut driver,
            None,
            &store,
        )
        .unwrap();

        let (non_gpu_id, _) = build_manifest(SnapshotParts::MEMORY, None)
            .commit(&store)
            .unwrap();
        let (valid_gpu_id, _) = build_manifest(SnapshotParts::ALL, Some(captured.meta.clone()))
            .commit(&store)
            .unwrap();
        let mut bad_meta = captured.meta.clone();
        bad_meta.card_model = "NVIDIA A100".into();
        let (tampered_gpu_id, _) = build_manifest(SnapshotParts::ALL, Some(bad_meta))
            .commit(&store)
            .unwrap();

        let send_manifest = |conn: &mut UnixStream, seq: u64, manifest: BlobId| {
            let msg = RuntimeControlMessage::StartFromManifest(RuntimeStartFromManifest {
                job_id: JobId::new(1, 13),
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                manifest,
                spec_blob: BlobId::ZERO,
                mode: SpawnMode::Resume,
                lease_deadline_ms: 60_000,
            });
            conn.write_all(&msg.encode_frame(seq).unwrap()).unwrap();
            match read_frame(conn) {
                RuntimeControlMessage::Error { message, .. } => message,
                other => panic!("expected Error, got {other:?}"),
            }
        };

        // Case A: Non-GPU warden with GPU manifest -> refused.
        {
            let (mut guard, mut conn, _lines) = control_warden(&tmp, &[]);
            let msg = send_manifest(&mut conn, 1, valid_gpu_id);
            assert!(
                msg.contains("manifest contains GPU snapshot metadata"),
                "{msg}"
            );
            let kill = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 });
            conn.write_all(&kill.encode_frame(2).unwrap()).unwrap();
            assert!(guard.wait_timeout(Duration::from_secs(10)).success());
        }

        // Case B: GPU warden (mismatched PCI device ID) -> tests non-GPU manifest, tampered manifest, and hardware mismatch.
        {
            let broker_path = tmp.path.join("unused.sock");
            let wrong_pci_spec = format!(
                "minor=3,id=0x300,uuid={UUID},pci=0000:2b:00.0,pci-id=10de:2900,vram=85899345920,model=NVIDIA B200"
            );
            let flags = [
                "--gpu-broker",
                broker_path.to_str().unwrap(),
                "--nvidia-driver",
                DRIVER,
                "--nvidia-gpu",
                &wrong_pci_spec,
            ];
            let (mut guard, mut conn, _lines) = control_warden(&tmp, &flags);

            let msg1 = send_manifest(&mut conn, 1, non_gpu_id);
            assert!(
                msg1.contains("manifest has no GPU snapshot metadata"),
                "{msg1}"
            );

            let msg2 = send_manifest(&mut conn, 2, tampered_gpu_id);
            assert!(msg2.contains("card_model mismatch"), "{msg2}");

            let msg3 = send_manifest(&mut conn, 3, valid_gpu_id);
            assert!(msg3.contains("PCI ID mismatch"), "{msg3}");

            let kill = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 });
            conn.write_all(&kill.encode_frame(4).unwrap()).unwrap();
            assert!(guard.wait_timeout(Duration::from_secs(10)).success());
        }

        // Case C: GPU warden (matching H100 580.196.11) + valid GPU manifest -> passes GPU
        // manifest validation (no longer fails with the old "driver unavailable" refusal)
        // and proceeds into restore (which fails here because the synthetic manifest has no
        // real memory/task blobs and `unused.sock` is not listening).
        {
            let broker_path = tmp.path.join("unused.sock");
            let matching_spec = format!(
                "minor=3,id=0x300,uuid={UUID},pci=0000:2b:00.0,pci-id=10de:2330,vram=85899345920,model=NVIDIA H100 80GB HBM3"
            );
            let flags = [
                "--gpu-broker",
                broker_path.to_str().unwrap(),
                "--nvidia-driver",
                DRIVER,
                "--nvidia-gpu",
                &matching_spec,
            ];
            let (mut guard, mut conn, _lines) = control_warden(&tmp, &flags);

            let msg = send_manifest(&mut conn, 1, valid_gpu_id);
            assert!(
                !msg.contains("driver unavailable") && !msg.contains("mismatch"),
                "Case C must pass GPU manifest validation and proceed to restore: {msg}"
            );

            let kill = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 });
            conn.write_all(&kill.encode_frame(2).unwrap()).unwrap();
            assert!(guard.wait_timeout(Duration::from_secs(10)).success());
        }
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux_gpu_checkpoint_helper_tests {
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, OnceLock, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
    use rvisor_image::{ImageConfig, IngestOptions, ingest_dir};
    use rvisor_protocol::{
        Attempt, BlobId, ExitReason, ExitRecord, FrameHeader, JobId, PlacementEpoch,
        RuntimeControlMessage, RuntimeSnapshot, RuntimeStartColdBoot, RuntimeStartFromManifest,
        RuntimeStatus, RuntimeTerminate, SnapshotMode, SnapshotParts as ProtoParts, SpawnMode,
    };
    use rvisor_warden::runtime::RunningSandbox;
    use rvisor_warden_gpuio::{BrokerServer, FnExecutor, parse_cli_args};

    use super::UniqueTempDir;

    const TIMEOUT: Duration = Duration::from_secs(60);
    const BROKER_ENV: &str = "RVISOR_WARDEN_GPU_CKPT_HELPER_BROKER";
    const ARG_SEP: char = '\x1f';
    const DRIVER: &str = "580.196.11";
    const UUID_A: &str = "GPU-0a0b0c0d-0e0f-1011-1213-141516171819";
    const UUID_B: &str = "GPU-1a1b1c1d-1e1f-2021-2223-242526272829";
    const CARD_INFO_SIZE: usize = 72;
    const ENOTTY: i32 = 25;

    #[cfg(target_arch = "x86_64")]
    const GUEST_TARGET: &str = "x86_64-unknown-linux-musl";
    #[cfg(target_arch = "aarch64")]
    const GUEST_TARGET: &str = "aarch64-unknown-linux-musl";

    struct ChildGuard(Option<Child>);

    impl ChildGuard {
        fn wait_timeout(&mut self, timeout: Duration) -> ExitStatus {
            let deadline = Instant::now() + timeout;
            let child = self.0.as_mut().expect("child running");
            loop {
                if let Some(status) = child.try_wait().expect("try_wait") {
                    self.0 = None;
                    return status;
                }
                assert!(
                    Instant::now() < deadline,
                    "child timed out after {timeout:?}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[test]
    fn subproc_gpu_ckpt_helper_broker() {
        let Ok(_kind) = std::env::var(BROKER_ENV) else {
            return;
        };
        let args = std::env::var(format!("{BROKER_ENV}_ARGS")).unwrap();
        let args: Vec<&str> = args.split(ARG_SEP).collect();
        let opts = parse_cli_args(args).unwrap().unwrap();
        let server =
            BrokerServer::bind_with_executor(opts.config, Arc::new(FnExecutor(standin_driver)))
                .expect("bind stand-in broker");
        println!("READY stand-in");
        server.run().expect("stand-in broker run");
        std::process::exit(0);
    }

    fn standin_driver(fd: i32, request: u64, block: &mut [u8]) -> Result<i32, i32> {
        let node = fs::read_link(format!("/proc/self/fd/{fd}")).map_err(|_| ENOTTY)?;
        let card_info = (3 << 30) | ((32 * CARD_INFO_SIZE as u64) << 16) | (0x46 << 8) | 0xC8;
        if !node.ends_with("nvidiactl") {
            return Err(ENOTTY);
        }
        if request != card_info {
            return rvisor_warden_gpu::sandbox::standin_uuid_check(
                request,
                block,
                0x300,
                if node.ends_with("dev2/nvidiactl") {
                    UUID_B
                } else {
                    UUID_A
                },
            );
        }
        if block.len() != 32 * CARD_INFO_SIZE {
            return Err(ENOTTY);
        }
        block.fill(0);
        let e = &mut block[0..CARD_INFO_SIZE];
        e[0] = 1;
        e[8] = 3;
        e[12..14].copy_from_slice(&0x10DEu16.to_le_bytes());
        e[14..16].copy_from_slice(&0x2330u16.to_le_bytes());
        e[16..20].copy_from_slice(&0x300u32.to_le_bytes());
        e[20..22].copy_from_slice(&43u16.to_le_bytes());
        e[48..56].copy_from_slice(&(80u64 << 30).to_le_bytes());
        e[56..60].copy_from_slice(&3u32.to_le_bytes());
        e[60..65].copy_from_slice(b"nvhst");
        Ok(0)
    }

    struct Broker {
        child: ChildGuard,
        socket: PathBuf,
    }

    impl Broker {
        fn spawn(socket: PathBuf, allow: &Path) -> Self {
            // In-process sandboxes map the broker's arena at the same fixed address.
            static NEXT_BASE: AtomicU64 = AtomicU64::new(0x3100_0000_0000);
            let arena_base = NEXT_BASE.fetch_add(4 << 20, Ordering::Relaxed);
            let args = [
                "--socket",
                socket.to_str().unwrap(),
                "--arena-base",
                &arena_base.to_string(),
                "--arena-size",
                "4194304",
                "--workers",
                "2",
                "--allow-prefix",
                allow.to_str().unwrap(),
            ]
            .join(&ARG_SEP.to_string());
            let child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "linux_gpu_checkpoint_helper_tests::subproc_gpu_ckpt_helper_broker",
                    "--nocapture",
                    "--quiet",
                ])
                .env(BROKER_ENV, "standin")
                .env(format!("{BROKER_ENV}_ARGS"), args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn broker");
            let mut child = ChildGuard(Some(child));
            let stdout = child.0.as_mut().unwrap().stdout.take().unwrap();
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if line.starts_with("READY") {
                        let _ = tx.send(());
                    }
                }
            });
            rx.recv_timeout(TIMEOUT)
                .expect("broker never printed READY");
            Self { child, socket }
        }

        fn stop(&self) {
            use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process, waitid};

            let pid = Pid::from_child(self.child.0.as_ref().unwrap());
            kill_process(pid, Signal::STOP).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let options = WaitIdOptions::STOPPED | WaitIdOptions::NOHANG;
            while waitid(WaitId::Pid(pid), options).unwrap().is_none() {
                assert!(Instant::now() < deadline, "broker did not stop");
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn stop_and_release_fifo(&self, dev: &Path) -> fs::File {
            self.stop();
            // Pair with the guest's read-only open only after the broker has stopped.
            fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(dev.join("nvidiactl"))
                .unwrap()
        }

        fn kill_stopped(mut self) {
            use std::os::unix::process::ExitStatusExt;
            self.child.0.as_mut().unwrap().kill().unwrap();
            assert_eq!(
                self.wait_exit().signal(),
                Some(rustix::process::Signal::KILL.as_raw())
            );
        }

        fn wait_exit(mut self) -> ExitStatus {
            self.child.wait_timeout(Duration::from_secs(10))
        }
    }

    fn stub_guest_elf() -> &'static Path {
        static ELF: OnceLock<PathBuf> = OnceLock::new();
        ELF.get_or_init(|| {
            static BUILD_SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
            let out = dir.join("gpu_ckpt_stub");
            let seq = BUILD_SEQ.fetch_add(1, Ordering::Relaxed);
            let build_dir = UniqueTempDir {
                path: dir.join(format!("gpu_ckpt_stub_build.{}.{seq}", std::process::id())),
            };
            fs::create_dir_all(&build_dir.path).expect("create stub build dir");
            let partial = build_dir.path.join("gpu_ckpt_stub");
            let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/guests/gpu_ckpt_stub.rs");
            let child = Command::new("rustc")
                .args(["--edition=2024", "--target", GUEST_TARGET])
                .args(["-C", "linker=rust-lld", "-C", "target-feature=+crt-static"])
                .args(["-C", "relocation-model=static", "-O", "-o"])
                .arg(&partial)
                .arg(&src)
                .stdin(Stdio::null())
                .spawn()
                .expect("spawn rustc for gpu_ckpt_stub");
            let status = ChildGuard(Some(child)).wait_timeout(Duration::from_secs(120));
            assert!(
                status.success(),
                "rustc failed building gpu_ckpt_stub: {status}"
            );
            if let Err(err) = fs::rename(&partial, &out)
                && err.kind() != std::io::ErrorKind::AlreadyExists
            {
                panic!("install gpu_ckpt_stub: {err}");
            }
            out
        })
    }

    fn standin_dev(tmp: &UniqueTempDir, name: &str) -> PathBuf {
        let dev = tmp.path.join(name);
        fs::create_dir_all(&dev).unwrap();
        for node in ["nvidiactl", "nvidia-uvm", "nvidia3"] {
            let status = Command::new("mkfifo").arg(dev.join(node)).status().unwrap();
            assert!(status.success(), "mkfifo {node}");
        }
        dev
    }

    fn build_stub_spec(
        store: &LocalDirStore,
        tmp: &UniqueTempDir,
        init_mode: &str,
        install_helper: bool,
        quiesce_cfg: &str,
        resume_cfg: &str,
    ) -> BlobId {
        let root = tmp.path.join("rootfs");
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(root.join("usr/bin")).unwrap();
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("tmp")).unwrap();
        let elf = stub_guest_elf();
        let init_dst = root.join("bin/init");
        fs::copy(elf, &init_dst).unwrap();
        fs::set_permissions(&init_dst, fs::Permissions::from_mode(0o755)).unwrap();
        if install_helper {
            let helper_dst = root.join("usr/bin/rvisor-gpu-checkpoint");
            fs::copy(elf, &helper_dst).unwrap();
            fs::set_permissions(&helper_dst, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(root.join("etc/ckpt-quiesce"), quiesce_cfg).unwrap();
        fs::write(root.join("etc/ckpt-resume"), resume_cfg).unwrap();

        let image = ingest_dir(
            store,
            &root,
            ImageConfig::default(),
            &IngestOptions::default(),
        )
        .expect("ingest stub rootfs")
        .image_id;
        store
            .put_cold_boot_spec(&ColdBootSpec {
                image,
                argv: vec!["/bin/init".into(), init_mode.into()],
                env: vec!["PATH=/usr/bin:/bin".into()],
                // The PTY drains through exit even after Terminate discards ordinary stdout.
                tty: init_mode == "fork-gpu-open",
                options: Default::default(),
            })
            .unwrap()
            .0
    }

    fn gpu_spec(uuid: &str) -> String {
        format!(
            "minor=3,id=0x300,uuid={uuid},pci=0000:03:00.0,pci-id=10de:2330,vram=85899345920,model=NVIDIA H100 80GB HBM3"
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_warden_inner(
        sock: &Path,
        blobs: &Path,
        journal: &Path,
        broker_sock: &Path,
        dev_dir: &Path,
        gpu: &str,
        capture_stderr: bool,
        stall_ms: Option<u64>,
    ) -> (
        ChildGuard,
        UnixStream,
        mpsc::Receiver<String>,
        Option<thread::JoinHandle<Vec<String>>>,
    ) {
        fs::create_dir_all(blobs).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"));
        cmd.args([
            "--control-socket",
            sock.to_str().unwrap(),
            "--blob-dir",
            blobs.to_str().unwrap(),
            "--exit-journal",
            journal.to_str().unwrap(),
            "--gpu-broker",
            broker_sock.to_str().unwrap(),
            "--nvidia-driver",
            DRIVER,
            "--nvidia-dev-dir",
            dev_dir.to_str().unwrap(),
            "--nvidia-gpu",
            gpu,
        ])
        .env_remove("RVISOR_PLATFORM")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if capture_stderr {
            Stdio::piped()
        } else {
            Stdio::inherit()
        });
        if let Some(ms) = stall_ms {
            cmd.args(["--gpu-resume-stall-ms", &ms.to_string()]);
        }
        let mut guard = ChildGuard(Some(cmd.spawn().expect("spawn control warden")));
        let stdout = guard.0.as_mut().unwrap().stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let stderr_handle = capture_stderr.then(|| {
            let stderr = guard.0.as_mut().unwrap().stderr.take().unwrap();
            thread::spawn(move || {
                BufReader::new(stderr)
                    .lines()
                    .map_while(Result::ok)
                    .collect()
            })
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let conn = loop {
            match UnixStream::connect(sock) {
                Ok(stream) => break stream,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Err(err) => panic!("connect to warden control socket: {err}"),
            }
        };
        conn.set_read_timeout(Some(TIMEOUT)).unwrap();
        (guard, conn, rx, stderr_handle)
    }

    fn spawn_warden(
        sock: &Path,
        blobs: &Path,
        journal: &Path,
        broker_sock: &Path,
        dev_dir: &Path,
        gpu: &str,
    ) -> (ChildGuard, UnixStream, mpsc::Receiver<String>) {
        let (guard, conn, rx, _) =
            spawn_warden_inner(sock, blobs, journal, broker_sock, dev_dir, gpu, false, None);
        (guard, conn, rx)
    }

    fn spawn_warden_with_stderr(
        sock: &Path,
        blobs: &Path,
        journal: &Path,
        broker_sock: &Path,
        dev_dir: &Path,
        gpu: &str,
    ) -> (
        ChildGuard,
        UnixStream,
        mpsc::Receiver<String>,
        thread::JoinHandle<Vec<String>>,
    ) {
        let (guard, conn, rx, stderr) =
            spawn_warden_inner(sock, blobs, journal, broker_sock, dev_dir, gpu, true, None);
        (guard, conn, rx, stderr.expect("stderr captured"))
    }

    fn read_frame(stream: &mut UnixStream) -> RuntimeControlMessage {
        read_frame_with_header(stream).1
    }

    fn read_frame_with_header(stream: &mut UnixStream) -> (FrameHeader, RuntimeControlMessage) {
        rvisor_warden_control::read_frame(
            stream,
            rvisor_warden_control::DEFAULT_MAX_FRAME_PAYLOAD_LEN,
        )
        .expect("read control frame")
        .expect("expected control frame")
    }

    fn wait_line<F: Fn(&str) -> bool>(
        rx: &mpsc::Receiver<String>,
        pred: F,
    ) -> (String, Vec<String>) {
        let mut seen = Vec::new();
        let deadline = Instant::now() + TIMEOUT;
        while let Ok(line) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            if pred(&line) {
                return (line, seen);
            }
            seen.push(line);
        }
        panic!("timed out waiting for stdout line; saw {seen:?}");
    }

    fn start_cold(conn: &mut UnixStream, job_id: JobId, spec_blob: BlobId) {
        let start = RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: 60_000,
        });
        conn.write_all(&start.encode_frame(1).unwrap()).unwrap();
        assert_eq!(read_frame(conn), RuntimeControlMessage::Ready);
    }

    fn gpu_snapshot_req(mode: SnapshotMode) -> RuntimeControlMessage {
        RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: PlacementEpoch(1),
            mode,
            parts: ProtoParts(ProtoParts::FS_AND_MEMORY.0 | ProtoParts::GPU.0),
        })
    }

    fn terminate_and_wait(conn: &mut UnixStream, seq: u64, guard: &mut ChildGuard, broker: Broker) {
        let kill = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 });
        conn.write_all(&kill.encode_frame(seq).unwrap()).unwrap();
        let exit = loop {
            if let RuntimeControlMessage::Exited(rec) = read_frame(conn) {
                break rec.reason;
            }
        };
        assert_eq!(exit, ExitReason::Killed);
        assert!(guard.wait_timeout(Duration::from_secs(10)).success());
        assert!(broker.wait_exit().success());
    }

    #[test]
    fn gpu_helper_quiesce_ok_commits_and_resumes_live() {
        let tmp = UniqueTempDir::new("gpu-helper-live-ok");
        let dev = standin_dev(&tmp, "dev");
        let broker = Broker::spawn(tmp.path.join("gpuio.sock"), &dev);
        let blobs = tmp.path.join("blobs");
        let store = LocalDirStore::open(&blobs).unwrap();
        let spec = build_stub_spec(
            &store,
            &tmp,
            "idle",
            true,
            "0\nok: quiesce 1 processes (pids=1)\n",
            "0\nok: resume 1 processes (restored=1 unlocked=1)\n",
        );

        let gpu = gpu_spec(UUID_A);
        let (mut guard, mut conn, lines) = spawn_warden(
            &tmp.path.join("control.sock"),
            &blobs,
            &tmp.path.join("exit.journal"),
            &broker.socket,
            &dev,
            &gpu,
        );
        start_cold(&mut conn, JobId::new(20, 1), spec);
        let _ = wait_line(&lines, |l| l == "READY");

        conn.write_all(
            &gpu_snapshot_req(SnapshotMode::Fork)
                .encode_frame(2)
                .unwrap(),
        )
        .unwrap();
        match read_frame(&mut conn) {
            RuntimeControlMessage::SnapshotCommitted(c) => {
                assert!(c.captured_parts.contains(ProtoParts::GPU));
                assert!(c.captured_parts.contains(ProtoParts::MEMORY));
            }
            other => panic!("expected SnapshotCommitted, got {other:?}"),
        }

        let (q_line, _) = wait_line(&lines, |l| l.starts_with("HELPER_CALL:quiesce "));
        assert!(q_line.contains("--timeout-ms"), "{q_line}");
        let (r_line, _) = wait_line(&lines, |l| l.starts_with("HELPER_CALL:resume"));
        assert_eq!(r_line, "HELPER_CALL:resume");

        terminate_and_wait(&mut conn, 3, &mut guard, broker);
    }

    #[test]
    fn gpu_helper_quiesce_exit4_refuses_without_resume() {
        let tmp = UniqueTempDir::new("gpu-helper-exit4");
        let dev = standin_dev(&tmp, "dev");
        let broker = Broker::spawn(tmp.path.join("gpuio.sock"), &dev);
        let blobs = tmp.path.join("blobs");
        let store = LocalDirStore::open(&blobs).unwrap();
        let spec = build_stub_spec(
            &store,
            &tmp,
            "idle",
            true,
            "4\nnot_supported: managed memory active\n",
            "0\nok: resume\n",
        );

        let gpu = gpu_spec(UUID_A);
        let (mut guard, mut conn, lines) = spawn_warden(
            &tmp.path.join("control.sock"),
            &blobs,
            &tmp.path.join("exit.journal"),
            &broker.socket,
            &dev,
            &gpu,
        );
        start_cold(&mut conn, JobId::new(20, 2), spec);
        let _ = wait_line(&lines, |l| l == "READY");

        conn.write_all(
            &gpu_snapshot_req(SnapshotMode::Fork)
                .encode_frame(2)
                .unwrap(),
        )
        .unwrap();
        match read_frame(&mut conn) {
            RuntimeControlMessage::Error { message, .. } => {
                assert!(message.contains("quiesce"), "{message}");
                assert!(message.contains("not checkpointable"), "{message}");
                assert!(message.contains("exit 4"), "{message}");
                assert!(
                    message.contains("not_supported: managed memory active"),
                    "{message}"
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }

        // Issue a second snapshot; seeing a second quiesce call with no resume in between
        // proves deterministically that exit 4 did not run resume.
        conn.write_all(
            &gpu_snapshot_req(SnapshotMode::Fork)
                .encode_frame(3)
                .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            read_frame(&mut conn),
            RuntimeControlMessage::Error { .. }
        ));

        let (q1, before1) = wait_line(&lines, |l| l.starts_with("HELPER_CALL:"));
        assert!(q1.starts_with("HELPER_CALL:quiesce "), "{q1} ({before1:?})");
        let (q2, before2) = wait_line(&lines, |l| l.starts_with("HELPER_CALL:"));
        assert!(
            q2.starts_with("HELPER_CALL:quiesce "),
            "resume must not run after exit 4; saw {q2} ({before2:?})"
        );

        terminate_and_wait(&mut conn, 4, &mut guard, broker);
    }

    #[test]
    fn gpu_helper_quiesce_exit3_refuses_lock_timeout() {
        let tmp = UniqueTempDir::new("gpu-helper-exit3");
        let dev = standin_dev(&tmp, "dev");
        let broker = Broker::spawn(tmp.path.join("gpuio.sock"), &dev);
        let blobs = tmp.path.join("blobs");
        let store = LocalDirStore::open(&blobs).unwrap();
        let spec = build_stub_spec(
            &store,
            &tmp,
            "idle",
            true,
            "3\nlock_timeout: pid 1 lock timed out; undo ok\n",
            "0\nok: resume\n",
        );

        let gpu = gpu_spec(UUID_A);
        let (mut guard, mut conn, lines) = spawn_warden(
            &tmp.path.join("control.sock"),
            &blobs,
            &tmp.path.join("exit.journal"),
            &broker.socket,
            &dev,
            &gpu,
        );
        start_cold(&mut conn, JobId::new(20, 3), spec);
        let _ = wait_line(&lines, |l| l == "READY");

        conn.write_all(
            &gpu_snapshot_req(SnapshotMode::Fork)
                .encode_frame(2)
                .unwrap(),
        )
        .unwrap();
        match read_frame(&mut conn) {
            RuntimeControlMessage::Error { message, .. } => {
                assert!(message.contains("quiesce"), "{message}");
                assert!(message.contains("lock timeout"), "{message}");
                assert!(message.contains("exit 3"), "{message}");
                assert!(
                    message.contains("lock_timeout: pid 1 lock timed out; undo ok"),
                    "{message}"
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }

        terminate_and_wait(&mut conn, 3, &mut guard, broker);
    }

    #[test]
    fn gpu_helper_missing_refuses_snapshot() {
        let tmp = UniqueTempDir::new("gpu-helper-missing");
        let dev = standin_dev(&tmp, "dev");
        let broker = Broker::spawn(tmp.path.join("gpuio.sock"), &dev);
        let blobs = tmp.path.join("blobs");
        let store = LocalDirStore::open(&blobs).unwrap();
        let spec = build_stub_spec(&store, &tmp, "idle", false, "", "");

        let gpu = gpu_spec(UUID_A);
        let (mut guard, mut conn, lines) = spawn_warden(
            &tmp.path.join("control.sock"),
            &blobs,
            &tmp.path.join("exit.journal"),
            &broker.socket,
            &dev,
            &gpu,
        );
        start_cold(&mut conn, JobId::new(20, 4), spec);
        let _ = wait_line(&lines, |l| l == "READY");

        for seq in [2u64, 3] {
            conn.write_all(
                &gpu_snapshot_req(SnapshotMode::Fork)
                    .encode_frame(seq)
                    .unwrap(),
            )
            .unwrap();
            match read_frame(&mut conn) {
                RuntimeControlMessage::Error { message, .. } => {
                    assert!(message.contains("quiesce"), "{message}");
                    assert!(
                        message.contains(rvisor_warden_gpu::driver_layer::CHECKPOINT_HELPER_BIN)
                            && message.contains("missing"),
                        "{message}"
                    );
                }
                other => panic!("expected Error, got {other:?}"),
            }
        }

        terminate_and_wait(&mut conn, 4, &mut guard, broker);
    }

    #[test]
    fn gpu_helper_snapshot_failure_after_quiesce_runs_rollback_resume() {
        let tmp = UniqueTempDir::new("gpu-helper-snap-fail");
        let dev = standin_dev(&tmp, "dev");
        let broker = Broker::spawn(tmp.path.join("gpuio.sock"), &dev);
        let blobs = tmp.path.join("blobs");
        let store = LocalDirStore::open(&blobs).unwrap();
        // Guest holds `/dev/nvidiactl` open; stand-in quiesce returns 0 without closing it,
        // so `FsSnapshotGuard` (with `allow_gpu_dev_fds = false`) refuses the snapshot and
        // `take_snapshot` must run rollback `resume`.
        let spec = build_stub_spec(
            &store,
            &tmp,
            "hold-gpu-fd",
            true,
            "0\nok: quiesce 1 processes (pids=1)\n",
            "0\nok: resume 1 processes (restored=1 unlocked=1)\n",
        );

        let gpu = gpu_spec(UUID_A);
        let (mut guard, mut conn, lines) = spawn_warden(
            &tmp.path.join("control.sock"),
            &blobs,
            &tmp.path.join("exit.journal"),
            &broker.socket,
            &dev,
            &gpu,
        );
        start_cold(&mut conn, JobId::new(20, 5), spec);
        let _ = wait_line(&lines, |l| l == "READY");

        conn.write_all(
            &gpu_snapshot_req(SnapshotMode::Fork)
                .encode_frame(2)
                .unwrap(),
        )
        .unwrap();
        match read_frame(&mut conn) {
            RuntimeControlMessage::Error { message, .. } => {
                assert!(
                    message.contains("unsupported") || message.contains("refused"),
                    "{message}"
                );
            }
            other => panic!("expected Error from FsSnapshotGuard/VfsSnapshot, got {other:?}"),
        }

        let (q_line, _) = wait_line(&lines, |l| l.starts_with("HELPER_CALL:quiesce "));
        assert!(q_line.contains("--timeout-ms"), "{q_line}");
        let (r_line, _) = wait_line(&lines, |l| l.starts_with("HELPER_CALL:resume"));
        assert_eq!(r_line, "HELPER_CALL:resume");

        terminate_and_wait(&mut conn, 3, &mut guard, broker);
    }

    #[test]
    fn gpu_helper_resume_failure_after_live_snapshot_ends_sandbox() {
        let tmp = UniqueTempDir::new("gpu-helper-resume-fail");
        let dev = standin_dev(&tmp, "dev");
        let broker = Broker::spawn(tmp.path.join("gpuio.sock"), &dev);
        let blobs = tmp.path.join("blobs");
        let store = LocalDirStore::open(&blobs).unwrap();
        let spec = build_stub_spec(
            &store,
            &tmp,
            "idle",
            true,
            "0\nok: quiesce 1 processes (pids=1)\n",
            "1\nfailed: pid 1 restore: CUDA_ERROR_UNKNOWN\n",
        );

        let gpu = gpu_spec(UUID_A);
        let (mut guard, mut conn, lines) = spawn_warden(
            &tmp.path.join("control.sock"),
            &blobs,
            &tmp.path.join("exit.journal"),
            &broker.socket,
            &dev,
            &gpu,
        );
        start_cold(&mut conn, JobId::new(20, 6), spec);
        let _ = wait_line(&lines, |l| l == "READY");

        conn.write_all(
            &gpu_snapshot_req(SnapshotMode::Fork)
                .encode_frame(2)
                .unwrap(),
        )
        .unwrap();

        let mut saw_error: Option<String> = None;
        let mut saw_exit: Option<ExitReason> = None;
        while saw_error.is_none() || saw_exit.is_none() {
            match read_frame(&mut conn) {
                RuntimeControlMessage::Error { message, .. } => saw_error = Some(message),
                RuntimeControlMessage::Exited(rec) => saw_exit = Some(rec.reason),
                other => panic!("unexpected frame after resume failure: {other:?}"),
            }
        }
        let msg = saw_error.unwrap();
        assert!(msg.contains("resume"), "{msg}");
        assert!(msg.contains("exit 1"), "{msg}");
        assert!(
            msg.contains("failed: pid 1 restore: CUDA_ERROR_UNKNOWN"),
            "{msg}"
        );
        assert_eq!(saw_exit.unwrap(), ExitReason::Killed);

        drop(conn);
        assert!(guard.wait_timeout(Duration::from_secs(10)).success());
        assert!(broker.wait_exit().success());
    }

    fn stopped_manifest(
        tmp: &UniqueTempDir,
        blobs: &Path,
        job_id: JobId,
        init: &str,
        resume: &str,
    ) -> BlobId {
        let dev1 = standin_dev(tmp, "dev1");
        let broker1 = Broker::spawn(tmp.path.join("gpuio1.sock"), &dev1);
        let store = LocalDirStore::open(blobs).unwrap();
        let spec = build_stub_spec(
            &store,
            tmp,
            init,
            true,
            "0\nok: quiesce 1 processes (pids=1)\n",
            resume,
        );

        let gpu1 = gpu_spec(UUID_A);
        let (mut guard1, mut conn1, lines1) = spawn_warden(
            &tmp.path.join("control1.sock"),
            blobs,
            &tmp.path.join("exit1.journal"),
            &broker1.socket,
            &dev1,
            &gpu1,
        );
        start_cold(&mut conn1, job_id, spec);
        let _ = wait_line(&lines1, |l| l == "READY");

        conn1
            .write_all(
                &gpu_snapshot_req(SnapshotMode::Stop)
                    .encode_frame(2)
                    .unwrap(),
            )
            .unwrap();
        let manifest = match read_frame(&mut conn1) {
            RuntimeControlMessage::SnapshotCommitted(c) => c.manifest,
            other => panic!("expected SnapshotCommitted for Stop, got {other:?}"),
        };
        let kill1 = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 });
        conn1.write_all(&kill1.encode_frame(3).unwrap()).unwrap();
        loop {
            if let RuntimeControlMessage::Exited(_) = read_frame(&mut conn1) {
                break;
            }
        }
        drop(conn1);
        assert!(guard1.wait_timeout(Duration::from_secs(10)).success());
        assert!(broker1.wait_exit().success());
        for line in lines1.try_iter() {
            assert!(
                !line.starts_with("HELPER_CALL:resume"),
                "Stop snapshot must not run resume on source warden: {line}"
            );
        }

        manifest
    }

    #[test]
    fn gpu_helper_restore_runs_resume_with_uuid_remap() {
        let tmp = UniqueTempDir::new("gpu-helper-restore-map");
        let blobs = tmp.path.join("blobs");
        let job_id = JobId::new(20, 7);
        let manifest = stopped_manifest(
            &tmp,
            &blobs,
            job_id,
            "idle",
            "0\nok: resume 1 processes (restored=1 unlocked=1)\n",
        );

        // Restore in a fresh warden + broker with a different target GPU UUID (`UUID_B`).
        let dev2 = standin_dev(&tmp, "dev2");
        let broker2 = Broker::spawn(tmp.path.join("gpuio2.sock"), &dev2);
        let gpu2 = gpu_spec(UUID_B);
        let (mut guard2, mut conn2, lines2, stderr2) = spawn_warden_with_stderr(
            &tmp.path.join("control2.sock"),
            &blobs,
            &tmp.path.join("exit2.journal"),
            &broker2.socket,
            &dev2,
            &gpu2,
        );
        let restore = RuntimeControlMessage::StartFromManifest(RuntimeStartFromManifest {
            job_id,
            worker_id: 2,
            attempt: Attempt(2),
            epoch: PlacementEpoch(2),
            manifest,
            spec_blob: BlobId::ZERO,
            mode: SpawnMode::Resume,
            lease_deadline_ms: 60_000,
        });
        conn2.write_all(&restore.encode_frame(1).unwrap()).unwrap();
        assert_eq!(read_frame(&mut conn2), RuntimeControlMessage::Ready);

        let expected = format!("HELPER_CALL:resume --map {UUID_A}={UUID_B}");
        let (r_line, _) = wait_line(&lines2, |l| l.starts_with("HELPER_CALL:resume"));
        assert_eq!(r_line, expected);

        terminate_and_wait(&mut conn2, 2, &mut guard2, broker2);
        let stderr_lines = stderr2.join().expect("join stderr reader");
        let resume_lines: Vec<&String> = stderr_lines
            .iter()
            .filter(|l| l.starts_with("rvisor-warden: GPU checkpoint resume took "))
            .collect();
        assert_eq!(
            resume_lines.len(),
            1,
            "expected one GPU checkpoint resume timing line on stderr, got: {stderr_lines:?}"
        );
        let ms_str = resume_lines[0]
            .strip_prefix("rvisor-warden: GPU checkpoint resume took ")
            .and_then(|s| s.strip_suffix(" ms"))
            .expect("GPU checkpoint resume timing line format");
        assert!(
            !ms_str.is_empty() && ms_str.bytes().all(|b| b.is_ascii_digit()),
            "expected integer ms in `{}`",
            resume_lines[0]
        );
    }

    #[test]
    fn gpu_helper_restore_resume_failure_fails_start() {
        let tmp = UniqueTempDir::new("gpu-helper-restore-fail");
        let blobs = tmp.path.join("blobs");
        let job_id = JobId::new(20, 8);
        let manifest = stopped_manifest(
            &tmp,
            &blobs,
            job_id,
            "idle",
            "1\nfailed: restore rejected on target\n",
        );

        let dev2 = standin_dev(&tmp, "dev2");
        let broker2 = Broker::spawn(tmp.path.join("gpuio2.sock"), &dev2);
        let gpu2 = gpu_spec(UUID_B);
        let (mut guard2, mut conn2, _lines2, stderr2) = spawn_warden_with_stderr(
            &tmp.path.join("control2.sock"),
            &blobs,
            &tmp.path.join("exit2.journal"),
            &broker2.socket,
            &dev2,
            &gpu2,
        );
        let restore = RuntimeControlMessage::StartFromManifest(RuntimeStartFromManifest {
            job_id,
            worker_id: 2,
            attempt: Attempt(2),
            epoch: PlacementEpoch(2),
            manifest,
            spec_blob: BlobId::ZERO,
            mode: SpawnMode::Resume,
            lease_deadline_ms: 60_000,
        });
        conn2.write_all(&restore.encode_frame(1).unwrap()).unwrap();
        match read_frame(&mut conn2) {
            RuntimeControlMessage::Error { message, .. } => {
                assert!(message.contains("resume"), "{message}");
                assert!(message.contains("exit 1"), "{message}");
                assert!(
                    message.contains("failed: restore rejected on target"),
                    "{message}"
                );
            }
            other => panic!("expected Error on restore resume failure, got {other:?}"),
        }

        // Warden returned to Idle (no sandbox running) and exits cleanly on Terminate
        // without emitting `Exited`.
        let kill2 = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 });
        conn2.write_all(&kill2.encode_frame(2).unwrap()).unwrap();
        drop(conn2);
        assert!(guard2.wait_timeout(Duration::from_secs(10)).success());
        assert!(broker2.wait_exit().success());
        let stderr_lines = stderr2.join().expect("join stderr reader");
        assert!(
            !stderr_lines
                .iter()
                .any(|l| l.contains("GPU checkpoint resume took")),
            "failed restore must not emit GPU checkpoint resume timing line, got: {stderr_lines:?}"
        );
        for prefix in [
            "rvisor-warden: GPU checkpoint resume failed after ",
            "rvisor-warden: GPU checkpoint resume read: ",
        ] {
            assert_eq!(
                stderr_lines
                    .iter()
                    .filter(|l| l.starts_with(prefix))
                    .count(),
                1,
                "a failed restore reports how long the helper ran and what it read, got: {stderr_lines:?}"
            );
        }
    }

    #[test]
    fn exec_watch_restore_pages_in_past_stall_bound() {
        watched_restore("page-in", 500, 60_000, 0, false);
    }

    #[test]
    fn exec_watch_restore_stall_fails_start() {
        watched_restore("hang", 500, 60_000, 0, false);
    }

    #[test]
    fn running_gpu_teardown_with_stopped_broker_records_killed_exit() {
        terminate_with_stopped_broker("open-after-ready");
    }

    #[test]
    fn forked_child_in_stopped_broker_cannot_return_to_guest() {
        terminate_with_stopped_broker("fork-gpu-open");
    }

    #[test]
    fn escalation_during_gpu_fd_cleanup_with_stopped_broker_records_exit() {
        terminate_with_stopped_broker("hold-gpu-fd");
    }

    fn terminate_with_stopped_broker(init_mode: &str) {
        let tmp = UniqueTempDir::new("running-stopped-broker");
        let dev = standin_dev(&tmp, "dev");
        let broker = Broker::spawn(tmp.path.join("gpuio.sock"), &dev);
        let blobs = tmp.path.join("blobs");
        let store = LocalDirStore::open(&blobs).unwrap();
        let spec = build_stub_spec(&store, &tmp, init_mode, false, "", "");
        let journal = tmp.path.join("exit.journal");
        let (mut guard, mut conn, lines) = spawn_warden(
            &tmp.path.join("control.sock"),
            &blobs,
            &journal,
            &broker.socket,
            &dev,
            &gpu_spec(UUID_A),
        );
        start_cold(&mut conn, JobId::new(20, 14), spec);
        wait_line(&lines, |l| l == "READY");
        let _writer = if init_mode == "hold-gpu-fd" {
            broker.stop();
            let term = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 30_000 });
            conn.write_all(&term.encode_frame(2).unwrap()).unwrap();
            thread::sleep(Duration::from_secs(1));
            None
        } else {
            Some(broker.stop_and_release_fifo(&dev))
        };

        let timeout = Duration::from_secs(5);
        conn.set_read_timeout(Some(timeout)).unwrap();
        let term = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 });
        let start = Instant::now();
        conn.write_all(&term.encode_frame(3).unwrap()).unwrap();
        let (header, reply) = read_frame_with_header(&mut conn);
        let RuntimeControlMessage::Exited(record) = reply else {
            panic!("expected Exited after zero-grace Terminate");
        };
        assert!(start.elapsed() < timeout, "late Exited after Terminate");
        assert_eq!(header.correlation_id, 3);
        if init_mode == "hold-gpu-fd" {
            assert_eq!(record.reason, ExitReason::Signaled);
            assert_eq!(record.exit_code, rvisor_kernel_abi::signal::SIGTERM);
        } else {
            assert_eq!(record.reason, ExitReason::Killed);
        }
        assert_eq!(
            ExitRecord::decode(&fs::read(journal).unwrap()).unwrap(),
            record
        );
        assert!(guard.wait_timeout(timeout).success());
        broker.kill_stopped();
        if init_mode == "fork-gpu-open" {
            for line in lines {
                assert_ne!(line, "CHILD_OPEN_RETURNED", "child ran after GPU open");
            }
        }
    }

    fn launch_gpu_guest(
        broker: &Broker,
        dev: &Path,
        args: &[std::ffi::OsString],
    ) -> RunningSandbox {
        use rvisor_warden::fs_mount::SandboxFsConfig;
        use rvisor_warden::image::resolve_direct_elf;
        use rvisor_warden::runtime::PlatformBackend;
        use rvisor_warden_gpu::sandbox::GpuFlags;

        let mut flags = GpuFlags::default();
        for (key, value) in [
            ("--gpu-broker", broker.socket.to_str().unwrap()),
            ("--nvidia-driver", DRIVER),
            ("--nvidia-dev-dir", dev.to_str().unwrap()),
            ("--nvidia-gpu", &gpu_spec(UUID_A)),
        ] {
            flags.set(key, value.into()).unwrap();
        }
        let boot = resolve_direct_elf(stub_guest_elf(), args).unwrap();
        RunningSandbox::launch_with_fs(
            PlatformBackend::host_default(),
            boot,
            SandboxFsConfig {
                gpus: flags.resolve().unwrap(),
                ..SandboxFsConfig::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn socket_cycle_releases_gpu_proxy_after_sigterm() {
        check_gpu_proxy_release("socket-gpu-fd");
    }

    #[test]
    fn table_fd_releases_gpu_proxy_on_escalation() {
        check_gpu_proxy_release("hold-gpu-fd");
    }

    fn check_gpu_proxy_release(mode: &str) {
        use rvisor_kernel_abi::signal::SIGTERM;
        use rvisor_kernel_sys::TaskExit;

        let tmp = UniqueTempDir::new(mode);
        let dev = standin_dev(&tmp, "dev");
        let broker = Broker::spawn(tmp.path.join("gpuio.sock"), &dev);
        let mut sandbox = launch_gpu_guest(&broker, &dev, &[mode.into(), "notify-ready".into()]);
        let timeout = Duration::from_secs(5);
        let deadline = Instant::now() + timeout;
        while !sandbox.guestfs().is_ready() {
            assert!(
                Instant::now() < deadline,
                "{mode}: guest did not signal ready"
            );
            thread::sleep(Duration::from_millis(1));
        }
        let installed = sandbox.installed_gpus_weak().unwrap().upgrade().unwrap();
        let proxy = Arc::downgrade(installed.nvidia_proxy().unwrap());
        drop(installed);
        broker.stop();
        sandbox.send_sigterm().unwrap();
        if mode == "hold-gpu-fd" {
            let deadline = Instant::now() + timeout;
            let p = proxy.upgrade().unwrap();
            while p.passthrough().in_flight_tracker().in_flight_count() == 0 {
                assert!(Instant::now() < deadline, "GPU close did not start");
                thread::sleep(Duration::from_millis(1));
            }
            // Init already died of SIGTERM. Escalation still abandons its broker.
            let _ = sandbox.send_sigkill();
        }
        let Some(completion) = sandbox.recv_completion_timeout(timeout) else {
            broker.kill_stopped();
            panic!("{mode}: guest teardown stalled");
        };
        assert!(matches!(
            completion.result,
            Ok(TaskExit::Signaled { signo: SIGTERM, .. })
        ));
        drop(sandbox);
        let deadline = Instant::now() + timeout;
        while proxy.upgrade().is_some() {
            assert!(
                Instant::now() < deadline,
                "{mode}: NVIDIA proxy still alive after completion"
            );
            thread::sleep(Duration::from_millis(1));
        }
        broker.kill_stopped();
    }

    #[test]
    fn data_lease_breach_kills_guest_waiting_in_stopped_broker() {
        use rvisor_kernel_abi::signal::SIGKILL;
        use rvisor_kernel_sys::TaskExit;
        use rvisor_warden::runtime::now_unix_ms;
        use rvisor_warden_data::{FencingToken, HeldLeaseRecord, LeaseGuardian, LeaseKind};

        let tmp = UniqueTempDir::new("guardian-stopped-broker");
        let dev = standin_dev(&tmp, "dev");
        let broker = Broker::spawn(tmp.path.join("gpuio.sock"), &dev);
        let mut sandbox = launch_gpu_guest(&broker, &dev, &["open-after-ready".into()]);
        let guardian = Arc::new(LeaseGuardian::new());
        sandbox.attach_lease_guardian(guardian.clone()).unwrap();
        let installed = sandbox.installed_gpus_weak().unwrap().upgrade().unwrap();
        let tracker = installed
            .nvidia_proxy()
            .unwrap()
            .passthrough()
            .in_flight_tracker();
        let timeout = Duration::from_secs(5);
        let deadline = Instant::now() + timeout;
        while tracker.in_flight_count() == 0 {
            assert!(Instant::now() < deadline, "guest did not enter GPU open");
            thread::sleep(Duration::from_millis(1));
        }
        drop(installed);
        let _writer = broker.stop_and_release_fifo(&dev);
        guardian
            .register_lease(HeldLeaseRecord::new(
                77,
                "gpu-test",
                LeaseKind::Lock,
                FencingToken(5),
                Instant::now() + Duration::from_millis(200),
                now_unix_ms() + 200,
                Duration::from_millis(100),
            ))
            .unwrap();
        let completion = sandbox
            .recv_completion_timeout(timeout)
            .expect("data lease breach did not wake guest blocked in GPU open");
        assert!(matches!(
            completion.result,
            Ok(TaskExit::Signaled { signo: SIGKILL, .. })
        ));
        let breaches = sandbox.lease_breaches();
        assert_eq!(breaches.len(), 1);
        assert_eq!(breaches[0].object_id, 77);
        broker.kill_stopped();
    }

    #[test]
    fn exec_watch_restore_gpu_teardown_with_stopped_broker_returns_idle() {
        watched_restore("stopped-broker", 1_000, 60_000, 0, false);
    }

    #[test]
    fn exec_watch_restore_terminate_cancels_start() {
        watched_restore("hang", 30_000, 60_000, 0, true);
    }

    #[test]
    fn exec_watch_restore_lease_expiry_cancels_start() {
        watched_restore("hang", 30_000, 2_000, 0, false);
    }

    #[test]
    fn exec_watch_restore_renewed_lease_cancels_at_the_new_expiry() {
        watched_restore("renewed-lease", 30_000, 2_500, 5_000, false);
    }

    fn descendants(pid: u32) -> Vec<u32> {
        let mut pids = Vec::new();
        let tasks = match fs::read_dir(format!("/proc/{pid}/task")) {
            Ok(tasks) => tasks,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return pids,
            Err(e) => panic!("read tasks for {pid}: {e}"),
        };
        for task in tasks.flatten() {
            if let Ok(children) = fs::read_to_string(task.path().join("children")) {
                for child in children.split_whitespace() {
                    let child = child.parse().unwrap();
                    pids.push(child);
                    pids.extend(descendants(child));
                }
            }
        }
        pids
    }

    fn watched_restore(mode: &str, stall_ms: u64, lease_ms: u64, renew_ms: u64, cancel: bool) {
        let tmp = UniqueTempDir::new("watched-restore");
        let blobs = tmp.path.join("blobs");
        let job_id = JobId::new(20, 13);
        let manifest = stopped_manifest(&tmp, &blobs, job_id, mode, mode);
        let dev = standin_dev(&tmp, "dev2");
        let broker = Broker::spawn(tmp.path.join("target.sock"), &dev);
        let journal = tmp.path.join("exit2.journal");
        let (mut guard, mut conn, lines, stderr) = spawn_warden_inner(
            &tmp.path.join("control2.sock"),
            &blobs,
            &journal,
            &broker.socket,
            &dev,
            &gpu_spec(UUID_B),
            mode != "stopped-broker",
            Some(stall_ms),
        );
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let restore = RuntimeControlMessage::StartFromManifest(RuntimeStartFromManifest {
            job_id,
            worker_id: 2,
            attempt: Attempt(2),
            epoch: PlacementEpoch(2),
            manifest,
            spec_blob: BlobId::ZERO,
            mode: SpawnMode::Resume,
            lease_deadline_ms: lease_ms,
        });
        let sent = Instant::now();
        conn.write_all(&restore.encode_frame(1).unwrap()).unwrap();
        let lease = lease_ms < stall_ms;
        let term = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 })
            .encode_frame(3)
            .unwrap();
        if mode == "stopped-broker" {
            wait_line(&lines, |l| l.starts_with("HELPER_CALL:resume"));
            let reply_timeout = Duration::from_secs(8);
            let stop = Instant::now();
            let _writer = broker.stop_and_release_fifo(&dev);
            let mut stubs = descendants(guard.0.as_ref().unwrap().id());
            assert!(!stubs.is_empty(), "expected live guest stubs during resume");
            conn.set_read_timeout(Some(reply_timeout)).unwrap();
            let RuntimeControlMessage::Error { message, .. } = read_frame(&mut conn) else {
                panic!("expected stopped-broker start failure");
            };
            assert!(
                message.contains("GPU resume failed: checkpoint helper timed out ("),
                "{message}"
            );
            assert!(stop.elapsed() < reply_timeout, "late start failure");
            stubs.extend(descendants(guard.0.as_ref().unwrap().id()));
            let deadline = Instant::now() + Duration::from_secs(8);
            while stubs
                .iter()
                .any(|pid| Path::new(&format!("/proc/{pid}")).exists())
            {
                assert!(
                    Instant::now() < deadline,
                    "guest stubs survived failed start: {stubs:?}"
                );
                thread::sleep(Duration::from_millis(10));
            }
            if let Some(status) = guard.0.as_mut().unwrap().try_wait().unwrap() {
                panic!("warden exited after failed start: {status}");
            }
            conn.write_all(&RuntimeControlMessage::QueryStatus.encode_frame(2).unwrap())
                .unwrap();
            assert_eq!(
                read_frame(&mut conn),
                RuntimeControlMessage::Status(RuntimeStatus::Idle)
            );
            conn.write_all(&term).unwrap();
            assert!(guard.wait_timeout(Duration::from_secs(5)).success());
            assert!(!journal.exists());
            broker.kill_stopped();
            return;
        }
        if mode == "page-in" {
            assert_eq!(read_frame(&mut conn), RuntimeControlMessage::Ready);
            terminate_and_wait(&mut conn, 2, &mut guard, broker);
        } else {
            let warden_pid = guard.0.as_ref().unwrap().id();
            // The lease may run out before the helper is started; the start is cancelled either way.
            let stubs = if lease && renew_ms == 0 {
                Vec::new()
            } else {
                wait_line(&lines, |l| l.starts_with("HELPER_CALL:resume"));
                let stubs = descendants(warden_pid);
                assert!(!stubs.is_empty(), "expected live guest stubs during resume");
                stubs
            };
            let start = Instant::now();
            if cancel {
                conn.write_all(&term).unwrap();
            }
            if renew_ms != 0 {
                // Renewed once the resume is running, so the start already holds the first lease.
                let renew = RuntimeControlMessage::RenewLease {
                    lease_deadline_ms: renew_ms,
                };
                conn.write_all(&renew.encode_frame(4).unwrap()).unwrap();
                assert_eq!(read_frame(&mut conn), RuntimeControlMessage::RenewLeaseAck);
                assert_eq!(
                    lines
                        .recv_timeout(Duration::from_millis(renew_ms))
                        .expect("restore helper did not survive the original lease"),
                    "HELPER_CALL:past-original-lease"
                );
                assert!(sent.elapsed() > Duration::from_millis(lease_ms));
                assert!(start.elapsed() < Duration::from_millis(renew_ms));
                conn.set_read_timeout(Some(Duration::from_millis(renew_ms + 5_000)))
                    .unwrap();
            }
            let RuntimeControlMessage::Error { message, .. } = read_frame(&mut conn) else {
                panic!("expected start failure before idle termination");
            };
            if renew_ms != 0 {
                assert!(
                    sent.elapsed() > Duration::from_millis(lease_ms + 1_500),
                    "cancelled at the first expiry"
                );
            }
            let expected = if cancel || lease {
                "GPU resume cancelled ("
            } else {
                "GPU resume failed: checkpoint helper timed out ("
            };
            assert!(message.contains(expected), "{message}");
            assert!(start.elapsed() < Duration::from_millis(5_000 + renew_ms));
            for pid in stubs {
                assert!(
                    !Path::new(&format!("/proc/{pid}")).exists(),
                    "guest stub {pid} survived failure"
                );
            }
            assert!(broker.wait_exit().success());
            if !cancel {
                assert!(descendants(warden_pid).is_empty());
                conn.write_all(&term).unwrap();
            }
            assert!(guard.wait_timeout(Duration::from_secs(5)).success());
            assert_eq!(
                conn.read(&mut [0]).unwrap(),
                0,
                "unexpected frame after start failure"
            );
            assert!(!journal.exists());
        }
        let stderr = stderr.unwrap().join().unwrap();
        let timing = stderr
            .iter()
            .find(|l| l.starts_with("rvisor-warden: GPU checkpoint resume ") && l.ends_with(" ms"))
            .unwrap();
        let elapsed: u64 = timing
            .split_whitespace()
            .rev()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let stats = stderr
            .iter()
            .find(|l| l.starts_with("rvisor-warden: GPU checkpoint resume read:"))
            .unwrap();
        let counter = |name: &str| -> u64 {
            stats
                .split_whitespace()
                .find_map(|s| s.strip_prefix(name))
                .unwrap()
                .parse()
                .unwrap()
        };
        let gap = counter("longest_gap_ms=");
        assert!(gap <= elapsed, "{timing}, {stats}");
        if mode == "page-in" {
            assert!(elapsed > stall_ms, "{timing}, {stats}");
            assert!(
                counter("page_in_calls=") >= 16 && counter("bytes_read=") > 0,
                "{stats}"
            );
        } else if !cancel && !lease {
            assert!(gap >= stall_ms - 1, "{timing}, {stats}");
        }
    }

    #[test]
    fn gpu_snapshot_does_not_arm_gate_or_deadlock_concurrent_gpu_open() {
        let tmp = UniqueTempDir::new("gpu-snapshot-no-gate-deadlock");
        let dev = standin_dev(&tmp, "dev");
        let broker = Broker::spawn(tmp.path.join("gpuio.sock"), &dev);
        let blobs = tmp.path.join("blobs");
        let store = LocalDirStore::open(&blobs).unwrap();
        let spec = build_stub_spec(
            &store,
            &tmp,
            "churn-gpu-fd",
            true,
            "0\nok: quiesce 1 processes (pids=1)\n",
            "0\nok: resume 1 processes (pids=1)\n",
        );

        let gpu = gpu_spec(UUID_A);
        let (mut guard, mut conn, lines) = spawn_warden(
            &tmp.path.join("control.sock"),
            &blobs,
            &tmp.path.join("exit.journal"),
            &broker.socket,
            &dev,
            &gpu,
        );
        conn.set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        start_cold(&mut conn, JobId::new(20, 9), spec);
        let _ = wait_line(&lines, |l| l == "READY");

        conn.write_all(
            &gpu_snapshot_req(SnapshotMode::Fork)
                .encode_frame(2)
                .unwrap(),
        )
        .unwrap();
        match read_frame(&mut conn) {
            RuntimeControlMessage::SnapshotCommitted(_) => {}
            RuntimeControlMessage::Error { message, .. } => {
                assert!(
                    !message.contains("timed out") && !message.contains("timeout"),
                    "concurrent GPU open must not cause an STW timeout/deadlock: {message}"
                );
                assert!(
                    message.contains("refused") || message.contains("unsupported"),
                    "unexpected snapshot error during concurrent GPU open: {message}"
                );
            }
            other => panic!("expected SnapshotCommitted or Error without STW hang, got {other:?}"),
        }

        let (opens_line, _) = wait_line(&lines, |l| l.starts_with("OPENS:"));
        let opens: u64 = opens_line.strip_prefix("OPENS:").unwrap().parse().unwrap();
        assert!(
            opens >= 1,
            "the opener threads must have been opening /dev/nvidiactl until resume started"
        );
        let _ = wait_line(&lines, |l| l.starts_with("HELPER_CALL:quiesce "));
        let _ = wait_line(&lines, |l| l == "HELPER_CALL:resume");

        terminate_and_wait(&mut conn, 3, &mut guard, broker);
    }

    #[test]
    fn gpu_helper_rollback_resume_failure_ends_sandbox_with_both_errors() {
        let tmp = UniqueTempDir::new("gpu-helper-rollback-fail");
        let dev = standin_dev(&tmp, "dev");
        let broker = Broker::spawn(tmp.path.join("gpuio.sock"), &dev);
        let blobs = tmp.path.join("blobs");
        let store = LocalDirStore::open(&blobs).unwrap();
        let spec = build_stub_spec(
            &store,
            &tmp,
            "hold-gpu-fd",
            true,
            "0\nok: quiesce 1 processes (pids=1)\n",
            "1\nfailed: rollback restore exploded\n",
        );

        let gpu = gpu_spec(UUID_A);
        let (mut guard, mut conn, lines) = spawn_warden(
            &tmp.path.join("control.sock"),
            &blobs,
            &tmp.path.join("exit.journal"),
            &broker.socket,
            &dev,
            &gpu,
        );
        start_cold(&mut conn, JobId::new(20, 10), spec);
        let _ = wait_line(&lines, |l| l == "READY");

        conn.write_all(
            &gpu_snapshot_req(SnapshotMode::Fork)
                .encode_frame(2)
                .unwrap(),
        )
        .unwrap();

        let mut saw_error: Option<String> = None;
        let mut saw_exit: Option<ExitReason> = None;
        while saw_error.is_none() || saw_exit.is_none() {
            match read_frame(&mut conn) {
                RuntimeControlMessage::Error { message, .. } => saw_error = Some(message),
                RuntimeControlMessage::Exited(rec) => saw_exit = Some(rec.reason),
                other => panic!("unexpected frame after rollback failure: {other:?}"),
            }
        }
        let msg = saw_error.unwrap();
        assert!(
            msg.contains("unsupported") || msg.contains("refused"),
            "error must name snapshot failure: {msg}"
        );
        assert!(
            msg.contains("rollback") && msg.contains("failed: rollback restore exploded"),
            "error must name rollback failure: {msg}"
        );
        assert_eq!(saw_exit.unwrap(), ExitReason::Killed);

        drop(conn);
        assert!(guard.wait_timeout(Duration::from_secs(10)).success());
        assert!(broker.wait_exit().success());
    }

    #[test]
    fn gpu_helper_quiesce_exit1_runs_rollback_resume_and_keeps_running() {
        let tmp = UniqueTempDir::new("gpu-helper-quiesce-exit1-ok");
        let dev = standin_dev(&tmp, "dev");
        let broker = Broker::spawn(tmp.path.join("gpuio.sock"), &dev);
        let blobs = tmp.path.join("blobs");
        let store = LocalDirStore::open(&blobs).unwrap();
        let spec = build_stub_spec(
            &store,
            &tmp,
            "idle",
            true,
            "1\nfailed: pid 1 checkpoint failed; undo failed\n",
            "0\nok: resume 1 processes (restored=1 unlocked=1)\n",
        );

        let gpu = gpu_spec(UUID_A);
        let (mut guard, mut conn, lines) = spawn_warden(
            &tmp.path.join("control.sock"),
            &blobs,
            &tmp.path.join("exit.journal"),
            &broker.socket,
            &dev,
            &gpu,
        );
        start_cold(&mut conn, JobId::new(20, 11), spec);
        let _ = wait_line(&lines, |l| l == "READY");

        conn.write_all(
            &gpu_snapshot_req(SnapshotMode::Fork)
                .encode_frame(2)
                .unwrap(),
        )
        .unwrap();
        match read_frame(&mut conn) {
            RuntimeControlMessage::Error { message, .. } => {
                assert!(message.contains("quiesce"), "{message}");
                assert!(message.contains("exit 1"), "{message}");
                assert!(
                    message.contains("failed: pid 1 checkpoint failed; undo failed"),
                    "{message}"
                );
                assert!(!message.contains("rollback"), "{message}");
            }
            other => panic!("expected Error after quiesce exit 1, got {other:?}"),
        }

        let (q_line, _) = wait_line(&lines, |l| l.starts_with("HELPER_CALL:quiesce "));
        assert!(q_line.contains("--timeout-ms"), "{q_line}");
        let (r_line, _) = wait_line(&lines, |l| l == "HELPER_CALL:resume");
        assert_eq!(r_line, "HELPER_CALL:resume");

        terminate_and_wait(&mut conn, 3, &mut guard, broker);
    }

    #[test]
    fn gpu_helper_quiesce_exit1_with_failed_rollback_ends_sandbox() {
        let tmp = UniqueTempDir::new("gpu-helper-quiesce-exit1-fail");
        let dev = standin_dev(&tmp, "dev");
        let broker = Broker::spawn(tmp.path.join("gpuio.sock"), &dev);
        let blobs = tmp.path.join("blobs");
        let store = LocalDirStore::open(&blobs).unwrap();
        let spec = build_stub_spec(
            &store,
            &tmp,
            "idle",
            true,
            "1\nfailed: pid 1 checkpoint failed\n",
            "1\nfailed: pid 1 in failed state\n",
        );

        let gpu = gpu_spec(UUID_A);
        let (mut guard, mut conn, lines) = spawn_warden(
            &tmp.path.join("control.sock"),
            &blobs,
            &tmp.path.join("exit.journal"),
            &broker.socket,
            &dev,
            &gpu,
        );
        start_cold(&mut conn, JobId::new(20, 12), spec);
        let _ = wait_line(&lines, |l| l == "READY");

        conn.write_all(
            &gpu_snapshot_req(SnapshotMode::Fork)
                .encode_frame(2)
                .unwrap(),
        )
        .unwrap();

        let mut saw_error: Option<String> = None;
        let mut saw_exit: Option<ExitReason> = None;
        while saw_error.is_none() || saw_exit.is_none() {
            match read_frame(&mut conn) {
                RuntimeControlMessage::Error { message, .. } => saw_error = Some(message),
                RuntimeControlMessage::Exited(rec) => saw_exit = Some(rec.reason),
                other => panic!("unexpected frame after quiesce+rollback failure: {other:?}"),
            }
        }
        let msg = saw_error.unwrap();
        assert!(
            msg.contains("quiesce") && msg.contains("failed: pid 1 checkpoint failed"),
            "error must name quiesce failure: {msg}"
        );
        assert!(
            msg.contains("rollback") && msg.contains("failed: pid 1 in failed state"),
            "error must name rollback failure: {msg}"
        );
        assert_eq!(saw_exit.unwrap(), ExitReason::Killed);

        drop(conn);
        assert!(guard.wait_timeout(Duration::from_secs(10)).success());
        assert!(broker.wait_exit().success());
    }
}
