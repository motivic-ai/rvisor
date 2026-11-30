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
    GpuSnapshotMeta, SNAPSHOT_MANIFEST_VERSION, SavedClocks, SnapshotManifest, SnapshotMode,
    SnapshotParts,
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
        format_version: SNAPSHOT_MANIFEST_VERSION,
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

    // 1. Hardware mismatch: wrong card model, wrong PCI device ID, wrong driver version.
    let mismatch_cases: Vec<(&str, HostGpuConfig)> = vec![
        ("wrong model", {
            let mut g = h100_gpu(1, 0x200, 0x66);
            g.model_name = "NVIDIA B200 180GB".into();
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
    }
}
