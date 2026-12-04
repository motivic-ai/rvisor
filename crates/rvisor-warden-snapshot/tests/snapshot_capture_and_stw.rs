#![forbid(unsafe_code)]

mod snapshot_common;

use core::sync::atomic::{AtomicBool, Ordering};
use rvisor_blob::{BlobId, BlobStore, IndexEnvelope, MemoryStore};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE};
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_table::{ColumnSpec, QuiescenceDomain, TableConfig, TableSet};
use rvisor_kernel_task::{
    ClockRebase, StopTheWorldCoordinator, TaskHandleSet, TaskTables, WaitKind, WaitResult,
};
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{
    CaptureInput, CaptureOptions, FsRootRef, GpuSnapshotMeta, RVIM_FS_KIND, RestoreInput,
    RestoreOptions, SavedClocks, SchemaRegistry, SnapshotEngine, SnapshotError, SnapshotLineage,
    SnapshotManifest, SnapshotMode, SnapshotParts, TableSource, TableTarget,
    TransientSecretsProvider, address_space_object_id,
};
use snapshot_common::{MockPlatform, PAGE_SIZE_U64, WidgetRowV1, page_pattern, rw_prot, test_host};
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

// ===========================================================================
// Test 1: SnapshotParts validation (Issue #100 owner rules)
// ===========================================================================

#[test]
fn snapshot_parts_validation_and_manifest_roundtrip() {
    let _h = test_host();

    // Neither FILESYSTEM nor MEMORY -> rejected; MEMORY alone is a memory snapshot
    // that carries no filesystem state.
    assert!(matches!(
        SnapshotParts(0).validate(),
        Err(SnapshotError::InvalidParts(_))
    ));
    assert!(matches!(
        SnapshotParts::GPU.validate(),
        Err(SnapshotError::InvalidParts(_))
    ));
    assert!(SnapshotParts::MEMORY.validate().is_ok());

    // GPU without MEMORY -> MUST fail validation (Issue #100 owner decision!).
    assert!(matches!(
        SnapshotParts::FILESYSTEM
            .union(SnapshotParts::GPU)
            .validate(),
        Err(SnapshotError::InvalidParts(_))
    ));

    // Unknown bits -> rejected.
    assert!(matches!(
        SnapshotParts(SnapshotParts::FILESYSTEM.0 | (1 << 10)).validate(),
        Err(SnapshotError::InvalidParts(_))
    ));

    // Valid: FILESYSTEM alone (filesystem-only image).
    assert!(SnapshotParts::FS_ONLY.validate().is_ok());
    assert!(SnapshotParts::FS_ONLY.is_filesystem_only_image());

    // Valid: FILESYSTEM | MEMORY.
    assert!(SnapshotParts::FS_AND_MEMORY.validate().is_ok());
    assert!(!SnapshotParts::FS_AND_MEMORY.is_filesystem_only_image());

    // Valid: FILESYSTEM | MEMORY | GPU.
    assert!(SnapshotParts::ALL.validate().is_ok());

    let store = MemoryStore::new();
    let (fs_blob, _) = store.put_data(b"fs-root-data").unwrap();
    let (gpu_state_blob, _) = store.put_data(b"opaque-gpu-driver-checkpoint").unwrap();

    // Filesystem-only manifest round-trip.
    let fs_only_manifest = SnapshotManifest {
        format_version: 1,
        schema_epoch: 1,
        min_build: 1,
        arch: HostArch::Arm64,
        job_id: JobId::new(1, 100),
        parts: SnapshotParts::FS_ONLY,
        mode: SnapshotMode::Full,
        durable: true,
        family_id: 7,
        parent_manifest: None,
        sandbox_epoch: 1,
        saved_clocks: SavedClocks {
            monotonic_ns: 10,
            realtime_ns: 20,
            boottime_ns: 30,
        },
        table_entries: Vec::new(),
        memory_tree_root: None,
        memory_spaces: Vec::new(),
        file_contents: Vec::new(),
        fs_roots: vec![FsRootRef {
            mount_path: "/".into(),
            fs_kind: "extentfs".into(),
            root_blob: fs_blob,
            lease_epoch: 0,
        }],
        gpu_meta: None,
        transient_secrets: None,
        live_tasks: Vec::new(),
        guest_cpu: None,
        guestfs_state: None,
        volume_mounts: Vec::new(),
    };
    let (id, _) = fs_only_manifest.commit(&store).unwrap();
    let loaded = SnapshotManifest::load(&store, &id).unwrap();
    assert_eq!(loaded, fs_only_manifest);
    assert!(loaded.parts.is_filesystem_only_image());

    // GPU flag set without gpu_meta -> rejected!
    let mut bad_gpu = fs_only_manifest.clone();
    bad_gpu.parts = SnapshotParts::ALL;
    assert!(matches!(
        bad_gpu.validate(),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // GPU flag + gpu_meta -> valid & round-trips!
    let mut good_gpu = fs_only_manifest.clone();
    good_gpu.parts = SnapshotParts::ALL;
    good_gpu.gpu_meta = Some(GpuSnapshotMeta {
        card_model: "H100-SXM5-80GB".into(),
        driver_version: "560.35.03".into(),
        slice_profile: "full".into(),
        config_flags: 0x42,
        driver_state_blob: gpu_state_blob,
        gpu_memory_tree_root: None,
    });
    let (gpu_id, _) = good_gpu.commit(&store).unwrap();
    let loaded_gpu = SnapshotManifest::load(&store, &gpu_id).unwrap();
    assert_eq!(loaded_gpu, good_gpu);

    let mut image_root = fs_only_manifest.clone();
    image_root.fs_roots[0].fs_kind = RVIM_FS_KIND.into();
    for version in [1, 2] {
        image_root.format_version = version;
        let err = image_root.validate().unwrap_err();
        assert!(
            matches!(&err, SnapshotError::InvalidManifest(m) if m.contains("needs manifest version 3")),
            "version {version}: {err:?}"
        );
        assert!(image_root.commit(&store).is_err());
    }
    image_root.format_version = 3;
    let (image_id, _) = image_root.commit(&store).unwrap();
    assert_eq!(
        SnapshotManifest::load(&store, &image_id).unwrap(),
        image_root
    );
}

// ===========================================================================
// Test 2: Full vs Delta equivalence + Depth-10 restore WITHOUT parent manifests
//         + False-dirt filtering
// ===========================================================================

#[test]
fn full_vs_delta_equivalence_depth_10_parent_free_and_false_dirt() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    let quiescence = QuiescenceDomain::new();
    let table_set = TableSet::new(Arc::clone(&quiescence));
    let tasks = TaskTables::new(Arc::clone(&quiescence)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let clock_rebase = ClockRebase::new();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new();
    let mm = MmManager::new(&table_set, Arc::clone(&pool), platform, MmConfig::default()).unwrap();
    let reg = quiescence.register();

    // Custom columnar table participating in the 10-step delta chain.
    let widget_table = table_set.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        1,
    );
    let widget_lock = widget_table
        .add_padded_lock_column(LockLevel::ProcessTree)
        .unwrap();
    let widget_col = widget_table
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), widget_lock.domain())
        .unwrap();

    // Create an AddressSpace with a 64-page (256 KiB) anonymous mapping + a 16-page FileContent.
    let as_h = mm.create_address_space(&reg).unwrap();
    let base_va = 0x1000_0000u64;
    let num_pages = 64u64;
    mm.mmap_anonymous(
        &reg,
        as_h,
        base_va,
        num_pages * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();

    let fc_h = mm.create_file_content(&reg).unwrap();
    let fc_pages = 16u64;

    // Seed initial pages & table rows.
    let mut expected_as_pages: Vec<[u8; PAGE_SIZE]> = Vec::with_capacity(num_pages as usize);
    for p in 0..num_pages {
        let pat = page_pattern(0, p);
        mm.copy_out(as_h, base_va + p * PAGE_SIZE_U64, &pat)
            .unwrap();
        expected_as_pages.push(pat);
    }
    let mut expected_fc_pages: Vec<[u8; PAGE_SIZE]> = Vec::with_capacity(fc_pages as usize);
    for p in 0..fc_pages {
        let pat = page_pattern(99, p);
        mm.write_file(fc_h, p * PAGE_SIZE_U64, &pat).unwrap();
        expected_fc_pages.push(pat);
    }

    let mut widget_handles = Vec::new();
    for i in 0..8u64 {
        let mut draft = widget_table.alloc_draft(&reg).unwrap();
        widget_col.init(
            &mut draft,
            WidgetRowV1 {
                id: i,
                value: i * 100,
            },
        );
        widget_handles.push(draft.publish());
    }

    let mut lineage = SnapshotLineage::new();
    let initial_family = lineage.family_id;
    let mut delta_manifest_ids = Vec::new();
    let mut total_false_dirty = 0u64;

    // Capture step 0 (initial delta) + steps 1..=10 (10-step delta chain!).
    for step in 0..=10u64 {
        if step > 0 {
            // Mutate 4 pages of AddressSpace with NEW content.
            for k in 0..4u64 {
                let p = (step * 5 + k * 7) % num_pages;
                let pat = page_pattern(step, p);
                mm.copy_out(as_h, base_va + p * PAGE_SIZE_U64, &pat)
                    .unwrap();
                expected_as_pages[p as usize] = pat;
            }
            // Write 2 FALSE-DIRTY pages (exact same bytes written back -> triggers software dirty,
            // MUST be detected and skipped by Issue #100 false-dirt filtering!).
            for k in 0..2u64 {
                let p = (step * 3 + k * 11 + 1) % num_pages;
                let same = expected_as_pages[p as usize];
                mm.copy_out(as_h, base_va + p * PAGE_SIZE_U64, &same)
                    .unwrap();
            }
            // Mutate 2 pages of FileContent.
            for k in 0..2u64 {
                let p = (step * 2 + k) % fc_pages;
                let pat = page_pattern(1000 + step, p);
                mm.write_file(fc_h, p * PAGE_SIZE_U64, &pat).unwrap();
                expected_fc_pages[p as usize] = pat;
            }
            // Mutate 1 row in widget_table.
            let row_idx = (step as usize) % widget_handles.len();
            let mut wg = widget_lock
                .write(&widget_table, widget_handles[row_idx])
                .unwrap();
            wg.write(&widget_col).value = step * 1000 + (row_idx as u64);
        }

        let tbl_src = TableSource::new("widgets", &widget_table);
        let input = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &quiescence,
            clock_rebase: Some(&clock_rebase),
            mm: Some(&mm),
            address_spaces: &[(1, as_h)],
            file_contents: &[(1, fc_h)],
            tables: &[&tbl_src],
            secrets_provider: None,
        };
        let committed = SnapshotEngine::capture_snapshot(
            &input,
            &store,
            CaptureOptions::durable_delta(JobId::new(1, 1), HostArch::Arm64),
            &mut lineage,
            |_| {},
        )
        .unwrap();

        assert_eq!(committed.manifest.family_id, initial_family);
        if step == 0 {
            assert_eq!(committed.manifest.parent_manifest, None);
        } else {
            assert_eq!(
                committed.manifest.parent_manifest,
                Some(*delta_manifest_ids.last().unwrap())
            );
            total_false_dirty += committed.stats.false_dirty_pages;
        }
        delta_manifest_ids.push(committed.manifest_id);
    }

    assert!(
        total_false_dirty >= 10,
        "expected false-dirty pages to be detected & filtered across delta steps, got {total_false_dirty}"
    );

    // Capture a FULL snapshot of the exact same final state!
    let mut full_lineage = lineage.clone();
    let tbl_src = TableSource::new("widgets", &widget_table);
    let full_input = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &quiescence,
        clock_rebase: Some(&clock_rebase),
        mm: Some(&mm),
        address_spaces: &[(1, as_h)],
        file_contents: &[(1, fc_h)],
        tables: &[&tbl_src],
        secrets_provider: None,
    };
    let full_committed = SnapshotEngine::capture_snapshot(
        &full_input,
        &store,
        CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64),
        &mut full_lineage,
        |_| {},
    )
    .unwrap();

    // Full snapshot MUST start a fresh family and hold ZERO parent_manifest reference!
    assert_ne!(full_committed.manifest.family_id, initial_family);
    assert_eq!(full_committed.manifest.parent_manifest, None);
    assert_eq!(full_committed.manifest.mode, SnapshotMode::Full);

    // DELETE ALL PARENT MANIFESTS (steps 0..10) from BlobStore BEFORE restoring step 10!
    // Proves Issue #100 depth-independent restore NEVER reads parent manifests!
    for parent_id in &delta_manifest_ids[..10] {
        assert!(store.delete(parent_id, None).unwrap());
    }
    let depth10_id = *delta_manifest_ids.last().unwrap();

    // Helper: restore a manifest into a completely fresh MmManager + Table and verify bit-for-bit!
    let verify_restore = |manifest_id: &BlobId| {
        let q2 = QuiescenceDomain::new();
        let ts2 = TableSet::new(Arc::clone(&q2));
        let pool2 = Arc::new(ExtentPool::new());
        let plat2 = MockPlatform::new();
        let mm2 = MmManager::new(&ts2, pool2, plat2, MmConfig::default()).unwrap();
        let reg2 = q2.register();
        let mut wt2 = ts2.create_table_with_schema_version::<Task>(
            TableConfig {
                chunk_shift: 4,
                ..TableConfig::small()
            },
            1,
        );
        let wl2 = wt2.add_padded_lock_column(LockLevel::ProcessTree).unwrap();
        let wc2 = wt2
            .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), wl2.domain())
            .unwrap();

        let schema_reg = SchemaRegistry::new();
        let clk2 = ClockRebase::new();
        let mut tgt = TableTarget::new("widgets", &mut wt2);
        let mut tables_slice: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] =
            [&mut tgt];
        let mut r_input = RestoreInput {
            schema_registry: &schema_reg,
            clock_rebase: &clk2,
            tasks: None,
            mm: Some(&mm2),
            thread: Some(&reg2),
            deferred: None,
            tables: &mut tables_slice,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let restored = SnapshotEngine::restore_snapshot(
            &store,
            manifest_id,
            RestoreOptions::resume(1),
            &mut r_input,
        )
        .unwrap();

        // Verify lazy restore faulted ZERO pages upfront!
        for b in &restored.backings {
            assert_eq!(b.stats().page_in_calls, 0);
        }

        // Verify bit-for-bit AddressSpace memory equivalence!
        let restored_as = restored.restored_spaces[0].1;
        let mut buf = vec![0u8; PAGE_SIZE];
        for (p, expected) in expected_as_pages.iter().enumerate() {
            mm2.copy_in(restored_as, base_va + (p as u64) * PAGE_SIZE_U64, &mut buf)
                .unwrap();
            assert_eq!(
                buf.as_slice(),
                expected.as_slice(),
                "AddressSpace page {p} mismatch for manifest {manifest_id:?}"
            );
        }

        // Verify bit-for-bit FileContent equivalence!
        let restored_fc = restored.restored_files[0].1;
        for (p, expected) in expected_fc_pages.iter().enumerate() {
            let n = mm2
                .read_file(restored_fc, (p as u64) * PAGE_SIZE_U64, &mut buf)
                .unwrap();
            assert_eq!(n, PAGE_SIZE);
            assert_eq!(
                buf.as_slice(),
                expected.as_slice(),
                "FileContent page {p} mismatch for manifest {manifest_id:?}"
            );
        }

        // Verify exact table rows equivalence (drop each LockLevel::ProcessTree guard before next).
        for (idx, &wh) in widget_handles.iter().enumerate() {
            let orig_val = *widget_lock
                .read(&widget_table, wh)
                .unwrap()
                .read(&widget_col);
            let rest_val = *wl2.read(&wt2, wh).unwrap().read(&wc2);
            assert_eq!(rest_val, orig_val, "table row {idx} mismatch");
        }

        let _ = mm2.destroy_address_space(&reg2, restored_as);
    };

    verify_restore(&depth10_id);
    verify_restore(&full_committed.manifest_id);
}

// ===========================================================================
// Test 3: Durable vs Transient Secrets + Envelope-Only Ref Discovery (GC Rule)
// ===========================================================================

struct DummySecretsProvider(Vec<u8>);

impl TransientSecretsProvider for DummySecretsProvider {
    fn capture_transient_secrets(&self) -> Result<Option<Vec<u8>>, SnapshotError> {
        Ok(Some(self.0.clone()))
    }
}

#[test]
fn durable_strips_and_forbids_secrets_and_envelopes_expose_full_blob_graph() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    let quiescence = QuiescenceDomain::new();
    let table_set = TableSet::new(Arc::clone(&quiescence));
    let tasks = TaskTables::new(Arc::clone(&quiescence)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new();
    let mm = MmManager::new(&table_set, pool, platform, MmConfig::default()).unwrap();
    let reg = quiescence.register();

    let as_h = mm.create_address_space(&reg).unwrap();
    let va = 0x2000_0000u64;
    mm.mmap_anonymous(
        &reg,
        as_h,
        va,
        8 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    for p in 0..8u64 {
        mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &page_pattern(7, p))
            .unwrap();
    }

    let (fs_blob, _) = store.put_data(b"root-fs-image").unwrap();
    let (gpu_blob, _) = store.put_data(b"gpu-ctx-bytes").unwrap();
    let secrets_provider = DummySecretsProvider(b"tls-1.3-session-secret-key".to_vec());

    let input = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &quiescence,
        clock_rebase: None,
        mm: Some(&mm),
        address_spaces: &[(1, as_h)],
        file_contents: &[],
        tables: &[],
        secrets_provider: Some(&secrets_provider),
    };

    // 1. Durable snapshot MUST strip transient secrets even when provider is supplied.
    let mut lineage = SnapshotLineage::new();
    let mut durable_opts = CaptureOptions::durable_full(JobId::new(1, 5), HostArch::Arm64);
    durable_opts.parts = SnapshotParts::ALL;
    durable_opts.fs_roots = vec![FsRootRef {
        mount_path: "/".into(),
        fs_kind: "extentfs".into(),
        root_blob: fs_blob,
        lease_epoch: 0,
    }];
    durable_opts.gpu_meta = Some(GpuSnapshotMeta {
        card_model: "B200".into(),
        driver_version: "570.0".into(),
        slice_profile: "full".into(),
        config_flags: 1,
        driver_state_blob: gpu_blob,
        gpu_memory_tree_root: None,
    });
    let durable_snap =
        SnapshotEngine::capture_snapshot(&input, &store, durable_opts, &mut lineage, |_| {})
            .unwrap();
    assert!(durable_snap.manifest.durable);
    assert_eq!(durable_snap.manifest.transient_secrets, None);

    // Explicitly forcing transient_secrets onto a durable manifest MUST fail validation & encode!
    let mut illegal = durable_snap.manifest.clone();
    illegal.transient_secrets = Some(b"forbidden".to_vec());
    assert!(matches!(
        illegal.validate(),
        Err(SnapshotError::TransientSecretsForbiddenInDurable)
    ));
    assert!(matches!(
        illegal.to_envelope(),
        Err(SnapshotError::TransientSecretsForbiddenInDurable)
    ));

    // 2. Transient manifest (`durable == false`) carries TLS secrets cleanly.
    let mut transient_opts = CaptureOptions::durable_delta(JobId::new(1, 5), HostArch::Arm64);
    transient_opts.durable = false;
    let transient_snap =
        SnapshotEngine::capture_snapshot(&input, &store, transient_opts, &mut lineage, |_| {})
            .unwrap();
    assert!(!transient_snap.manifest.durable);
    assert_eq!(
        transient_snap.manifest.transient_secrets.as_deref(),
        Some(b"tls-1.3-session-secret-key".as_slice())
    );

    // 3. Envelope-only graph traversal from `durable_snap.manifest_id` using ONLY
    //    `IndexEnvelope::parse_refs` MUST discover 100% of referenced blobs!
    let mut discovered: HashSet<BlobId> = HashSet::new();
    let mut queue: VecDeque<BlobId> = VecDeque::new();
    queue.push_back(durable_snap.manifest_id);
    discovered.insert(durable_snap.manifest_id);

    while let Some(id) = queue.pop_front() {
        if id.tag.class() == rvisor_blob::BlobClass::Index {
            let bytes = store.get(&id).unwrap();
            let (_kind, refs) = IndexEnvelope::parse_refs(&bytes).unwrap();
            for r in refs {
                if discovered.insert(r) {
                    queue.push_back(r);
                }
            }
        }
    }

    assert!(discovered.contains(&fs_blob));
    assert!(discovered.contains(&gpu_blob));
    let tree_root = durable_snap.manifest.memory_tree_root.unwrap();
    assert!(discovered.contains(&tree_root));
    // Verify EVERY data blob referenced by the extent tree was discovered from envelopes alone!
    let reader = rvisor_warden_snapshot::ExtentTreeReader::new(Arc::clone(&store), tree_root);
    for entry in reader.collect_all().unwrap() {
        if let rvisor_warden_snapshot::ExtentBacking::Blob { blob_id, .. } = entry.backing {
            assert!(
                discovered.contains(&blob_id),
                "data blob {blob_id:?} was not reachable from IndexEnvelope::parse_refs!"
            );
        }
    }
}

// ===========================================================================
// Test 4: STW + Concurrent Guest Mutation + Background Commit + Zero Leaks
//         + Short-Wait STW Timeout Rollback
// ===========================================================================

#[test]
fn stw_background_commit_concurrency_isolation_and_zero_extent_leaks() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    let quiescence = QuiescenceDomain::new();
    let table_set = TableSet::new(Arc::clone(&quiescence));
    let tasks = TaskTables::new(Arc::clone(&quiescence)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new();
    let mm = MmManager::new(&table_set, Arc::clone(&pool), platform, MmConfig::default()).unwrap();
    let reg = quiescence.register();

    let as_h = mm.create_address_space(&reg).unwrap();
    let va = 0x3000_0000u64;
    let num_pages = 32u64;
    mm.mmap_anonymous(
        &reg,
        as_h,
        va,
        num_pages * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();

    let frozen_expected: Vec<[u8; PAGE_SIZE]> =
        (0..num_pages).map(|p| page_pattern(11, p)).collect();
    for (p, pat) in frozen_expected.iter().enumerate() {
        mm.copy_out(as_h, va + (p as u64) * PAGE_SIZE_U64, pat)
            .unwrap();
    }

    let frames_before = pool.live_frames();
    let lineage = SnapshotLineage::new();
    let input = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &quiescence,
        clock_rebase: None,
        mm: Some(&mm),
        address_spaces: &[(1, as_h)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };

    // Phase 1: STW capture — world MUST ALREADY be resumed upon return!
    let frozen = SnapshotEngine::prepare_snapshot_stw(
        &input,
        CaptureOptions::durable_delta(JobId::new(1, 20), HostArch::Arm64),
        &lineage,
        |_| {},
    )
    .unwrap();
    assert!(
        !stw.is_world_stopped(),
        "world MUST resume immediately before background hashing/commit"
    );
    assert_eq!(frozen.held_page_count(), num_pages as usize);

    // Spawn background commit while parent IMMEDIATELY overwrites EVERY SINGLE PAGE!
    let bg_handle = frozen.commit_in_background(Arc::clone(&store));

    // Mutate every page concurrently with background commit!
    let mutated_expected: Vec<[u8; PAGE_SIZE]> =
        (0..num_pages).map(|p| page_pattern(77, p)).collect();
    for (p, pat) in mutated_expected.iter().enumerate() {
        mm.copy_out(as_h, va + (p as u64) * PAGE_SIZE_U64, pat)
            .unwrap();
    }

    let committed = bg_handle.join().unwrap();

    // Parent MUST see its new mutated bytes!
    let mut buf = vec![0u8; PAGE_SIZE];
    for (p, expected) in mutated_expected.iter().enumerate() {
        mm.copy_in(as_h, va + (p as u64) * PAGE_SIZE_U64, &mut buf)
            .unwrap();
        assert_eq!(buf.as_slice(), expected.as_slice());
    }

    // Committed snapshot MUST contain exact pre-mutation frozen bytes!
    let reader = rvisor_warden_snapshot::ExtentTreeReader::new(
        Arc::clone(&store),
        committed.manifest.memory_tree_root.unwrap(),
    );
    for (p, expected) in frozen_expected.iter().enumerate() {
        let got = reader
            .read_page_bytes(
                address_space_object_id(1),
                (va / PAGE_SIZE_U64) + (p as u64),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            got.as_slice(),
            expected.as_slice(),
            "background commit observed torn/mutated guest memory on page {p}!"
        );
    }

    // ZERO leaked extent refcounts after background commit finishes!
    assert_eq!(
        pool.live_frames(),
        frames_before,
        "frozen extent holds must be completely released after commit"
    );

    // Also verify: parent destroys AddressSpace BEFORE commit completes (A:F9.2),
    // yet frozen holds keep extents alive until commit finishes, then live_frames drops cleanly!
    let frozen2 = SnapshotEngine::prepare_snapshot_stw(
        &input,
        CaptureOptions::durable_full(JobId::new(1, 20), HostArch::Arm64),
        &committed.lineage,
        |_| {},
    )
    .unwrap();
    mm.destroy_address_space(&reg, as_h).unwrap();
    // Frozen extents are STILL alive because `frozen2` holds them!
    assert!(pool.live_frames() >= num_pages as usize);
    let committed2 = frozen2.commit_to_store(&store).unwrap();
    // Now ONLY the shared trampoline page (1 frame) remains in ExtentPool!
    assert_eq!(
        pool.live_frames(),
        1,
        "all frozen frames must be reclaimed once parent and commit guard both drop"
    );

    // Verify committed2 still captured every mutated page intact!
    let reader2 = rvisor_warden_snapshot::ExtentTreeReader::new(
        Arc::clone(&store),
        committed2.manifest.memory_tree_root.unwrap(),
    );
    for (p, expected) in mutated_expected.iter().enumerate() {
        let got = reader2
            .read_page_bytes(
                address_space_object_id(1),
                (va / PAGE_SIZE_U64) + (p as u64),
            )
            .unwrap()
            .unwrap();
        assert_eq!(got.as_slice(), expected.as_slice());
    }
}

#[test]
fn stw_short_wait_timeout_aborts_cleanly_without_harming_sandbox() {
    let _h = test_host();
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let stw = StopTheWorldCoordinator::new();

    let reg_main = quiescence.register();
    let spawned = tasks
        .spawn_init_process(&reg_main, TaskHandleSet::default())
        .unwrap();
    let task_h = spawned.task;

    let stop_worker = Arc::new(AtomicBool::new(false));
    let short_done = Arc::new(AtomicBool::new(false));
    let t_tasks = Arc::clone(&tasks);
    let t_q = Arc::clone(&quiescence);
    let t_stop = Arc::clone(&stop_worker);
    let t_done = Arc::clone(&short_done);

    let worker = thread::spawn(move || {
        let mut reg = t_q.register();
        let mut owner = spawned.owner;
        let ticket = t_tasks.prepare_wait(task_h);
        let res = t_tasks.wait_with_ticket(&owner, &mut reg, ticket, WaitKind::Short, None);
        assert_eq!(
            res,
            WaitResult::Woken,
            "WaitKind::Short must NOT be aborted by STW timeout"
        );
        t_done.store(true, Ordering::Release);

        while !t_stop.load(Ordering::Acquire) {
            let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
            owner = o;
            thread::sleep(Duration::from_millis(1));
        }
        let _ = t_tasks.exit_task(owner, 0, &reg);
    });

    while !tasks.waiters().is_in_short_wait(task_h) {
        thread::yield_now();
    }

    let input: CaptureInput<'_, MockPlatform> = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &quiescence,
        clock_rebase: None,
        mm: None,
        address_spaces: &[],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let mut opts =
        CaptureOptions::filesystem_only(JobId::new(1, 99), HostArch::Arm64, SnapshotMode::Delta);
    opts.stw_timeout = Duration::from_millis(30);

    let lineage = SnapshotLineage::new();
    let err = SnapshotEngine::prepare_snapshot_stw(&input, opts.clone(), &lineage, |_| {});
    assert!(matches!(err, Err(SnapshotError::StopTimedOut)));
    assert!(!short_done.load(Ordering::Acquire));
    assert!(!stw.is_world_stopped());

    // Complete the Short wait -> subsequent snapshot MUST succeed!
    assert!(tasks.wake_task(task_h));
    while !short_done.load(Ordering::Acquire) {
        thread::yield_now();
    }

    opts.stw_timeout = Duration::from_secs(2);
    let ok = SnapshotEngine::prepare_snapshot_stw(&input, opts, &lineage, |_| {});
    assert!(ok.is_ok());

    stop_worker.store(true, Ordering::Release);
    worker.join().unwrap();
}

// ===========================================================================
// Test 10: munmap Propagation in Delta + Early Drop of FrozenSnapshot Leaks 0
// ===========================================================================

#[test]
fn munmap_removes_extents_and_aborted_frozen_snapshot_releases_all_holds() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    let q = QuiescenceDomain::new();
    let ts = TableSet::new(Arc::clone(&q));
    let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let pool = Arc::new(ExtentPool::new());
    let mm = MmManager::new(
        &ts,
        Arc::clone(&pool),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg = q.register();

    let as_h = mm.create_address_space(&reg).unwrap();
    let va = 0x7000_0000u64;
    mm.mmap_anonymous(
        &reg,
        as_h,
        va,
        16 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    for p in 0..16u64 {
        mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &page_pattern(42, p))
            .unwrap();
    }

    let mut lineage = SnapshotLineage::new();
    let input = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &q,
        clock_rebase: None,
        mm: Some(&mm),
        address_spaces: &[(1, as_h)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };

    // 1. Capture FrozenSnapshot and drop it WITHOUT committing -> zero leaked holds!
    let frames_before = pool.live_frames();
    {
        let frozen_aborted = SnapshotEngine::prepare_snapshot_stw(
            &input,
            CaptureOptions::durable_delta(JobId::new(1, 30), HostArch::Arm64),
            &lineage,
            |_| {},
        )
        .unwrap();
        assert_eq!(frozen_aborted.held_page_count(), 16);
        drop(frozen_aborted);
    }
    assert_eq!(pool.live_frames(), frames_before);

    // 2. Commit step 0 (all 16 pages), then munmap upper half [8..16), commit step 1 delta!
    let s0 = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 30), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();
    assert!(s0.manifest.memory_tree_root.is_some());

    mm.munmap(&reg, as_h, va + 8 * PAGE_SIZE_U64, 8 * PAGE_SIZE_U64)
        .unwrap();
    let s1 = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 30), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();

    let reader = rvisor_warden_snapshot::ExtentTreeReader::new(
        Arc::clone(&store),
        s1.manifest.memory_tree_root.unwrap(),
    );
    let base_page = va / PAGE_SIZE_U64;
    for p in 0..8u64 {
        assert!(
            reader
                .lookup_page(address_space_object_id(1), base_page + p)
                .unwrap()
                .is_some(),
            "kept page {p} must remain in ExtentTree"
        );
    }
    for p in 8..16u64 {
        assert!(
            reader
                .lookup_page(address_space_object_id(1), base_page + p)
                .unwrap()
                .is_none(),
            "unmapped page {p} must be removed from ExtentTree"
        );
    }

    mm.destroy_address_space(&reg, as_h).unwrap();
    assert_eq!(pool.live_frames(), 1, "only trampoline frame should remain");
}

// ===========================================================================
// Test 12: Item #2 — Non-destructive STW dirty-state rollback when
//          FrozenSnapshot is dropped or BlobStore commit fails
// ===========================================================================

struct FailingBlobStore {
    inner: Arc<MemoryStore>,
    fail_puts: AtomicBool,
}

impl BlobStore for FailingBlobStore {
    fn put(
        &self,
        id: &BlobId,
        data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        if self.fail_puts.load(Ordering::Acquire) {
            return Err(rvisor_blob::BlobError::Io(std::io::Error::other(
                "injected put failure",
            )));
        }
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        self.inner.get(id)
    }

    fn get_range(
        &self,
        id: &BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<rvisor_blob::BlobMeta>, rvisor_blob::BlobError> {
        self.inner.head(id)
    }

    fn delete(
        &self,
        id: &BlobId,
        expected_version: Option<&str>,
    ) -> Result<bool, rvisor_blob::BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(
        &self,
        class: Option<rvisor_blob::BlobClass>,
    ) -> Result<Vec<(BlobId, rvisor_blob::BlobMeta)>, rvisor_blob::BlobError> {
        self.inner.list(class)
    }
}

#[test]
fn aborted_or_failed_snapshot_rolls_back_dirty_state_without_losing_pages() {
    let _h = test_host();
    let backing_store = Arc::new(MemoryStore::new());
    let flakey = Arc::new(FailingBlobStore {
        inner: Arc::clone(&backing_store),
        fail_puts: AtomicBool::new(false),
    });
    let store: Arc<dyn BlobStore> = flakey.clone();

    let q = QuiescenceDomain::new();
    let ts = TableSet::new(Arc::clone(&q));
    let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let pool = Arc::new(ExtentPool::new());
    let mm = MmManager::new(
        &ts,
        Arc::clone(&pool),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg = q.register();

    let wt = ts.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        1,
    );
    let wl = wt.add_padded_lock_column(LockLevel::ProcessTree).unwrap();
    let wc = wt
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), wl.domain())
        .unwrap();
    let mut d = wt.alloc_draft(&reg).unwrap();
    wc.init(&mut d, WidgetRowV1 { id: 1, value: 100 });
    let row_h = d.publish();

    let as_h = mm.create_address_space(&reg).unwrap();
    let va = 0x2000_0000u64;
    mm.mmap_anonymous(
        &reg,
        as_h,
        va,
        8 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    for p in 0..8u64 {
        mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &page_pattern(1, p))
            .unwrap();
    }

    let tbl_src = TableSource::new("widgets", &wt);
    let input = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &q,
        clock_rebase: None,
        mm: Some(&mm),
        address_spaces: &[(1, as_h)],
        file_contents: &[],
        tables: &[&tbl_src],
        secrets_provider: None,
    };
    let mut lineage = SnapshotLineage::new();

    // Baseline S1 committed. After S1 drops its FrozenExtentHold, page extents are refcount == 1,
    // so subsequent guest writes modify the SAME ExtentId in-place!
    let _s1 = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_full(JobId::new(1, 50), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();

    // Modify page 2 in-place + mutate table row, then take FrozenSnapshot and DROP it without committing!
    let mod_p2 = page_pattern(200, 2);
    mm.copy_out(as_h, va + 2 * PAGE_SIZE_U64, &mod_p2).unwrap();
    wl.write(&wt, row_h).unwrap().write(&wc).value = 222;
    let frames_before_drop = pool.live_frames();
    {
        let dropped_frozen = SnapshotEngine::prepare_snapshot_stw(
            &input,
            CaptureOptions::durable_delta(JobId::new(1, 50), HostArch::Arm64),
            &lineage,
            |_| {},
        )
        .unwrap();
        drop(dropped_frozen);
    }
    assert_eq!(pool.live_frames(), frames_before_drop);

    // Next Delta S2 MUST STILL capture mod_p2 AND table row value == 222 (no lost dirty pages)!
    let s2 = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 50), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();
    let r2 = rvisor_warden_snapshot::ExtentTreeReader::new(
        Arc::clone(&store),
        s2.manifest.memory_tree_root.unwrap(),
    );
    assert_eq!(
        r2.read_page_bytes(address_space_object_id(1), (va / PAGE_SIZE_U64) + 2)
            .unwrap()
            .unwrap()
            .as_slice(),
        mod_p2.as_slice(),
        "dropped FrozenSnapshot must roll back dirty state so next delta captures page 2"
    );

    // Now modify page 5 in-place + mutate table row to 333, and fail commit in BlobStore!
    let mod_p5 = page_pattern(300, 5);
    mm.copy_out(as_h, va + 5 * PAGE_SIZE_U64, &mod_p5).unwrap();
    wl.write(&wt, row_h).unwrap().write(&wc).value = 333;
    flakey.fail_puts.store(true, Ordering::Release);
    let fail_res = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 50), HostArch::Arm64),
        &mut lineage,
        |_| {},
    );
    assert!(matches!(fail_res, Err(SnapshotError::Blob(_))));
    assert_eq!(pool.live_frames(), frames_before_drop);

    // Re-enable BlobStore and retry Delta S3 -> MUST capture mod_p5 AND table row value == 333!
    flakey.fail_puts.store(false, Ordering::Release);
    let s3 = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 50), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();
    let r3 = rvisor_warden_snapshot::ExtentTreeReader::new(
        Arc::clone(&store),
        s3.manifest.memory_tree_root.unwrap(),
    );
    assert_eq!(
        r3.read_page_bytes(address_space_object_id(1), (va / PAGE_SIZE_U64) + 5)
            .unwrap()
            .unwrap()
            .as_slice(),
        mod_p5.as_slice(),
        "failed BlobStore commit must roll back dirty state so retry captures page 5"
    );

    // Restore S3 table and verify row value == 333 survived BOTH the dropped and failed snapshots!
    let q_r = QuiescenceDomain::new();
    let ts_r = TableSet::new(Arc::clone(&q_r));
    let mut wt_r = ts_r.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        1,
    );
    let wl_r = wt_r.add_padded_lock_column(LockLevel::ProcessTree).unwrap();
    let wc_r = wt_r
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), wl_r.domain())
        .unwrap();
    let sr = SchemaRegistry::new();
    let clk = ClockRebase::new();
    let mut tgt = TableTarget::new("widgets", &mut wt_r);
    let mut targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] = [&mut tgt];
    let mut r_in: RestoreInput<'_, MockPlatform> = RestoreInput {
        schema_registry: &sr,
        clock_rebase: &clk,
        tasks: None,
        mm: None,
        thread: None,
        deferred: None,
        tables: &mut targets,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    SnapshotEngine::restore_snapshot(
        &store,
        &s3.manifest_id,
        RestoreOptions::resume(1),
        &mut r_in,
    )
    .unwrap();
    let restored_val = wl_r.read(&wt_r, row_h).unwrap().read(&wc_r).value;
    assert_eq!(restored_val, 333);

    mm.destroy_address_space(&reg, as_h).unwrap();
}
