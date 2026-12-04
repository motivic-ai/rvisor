#![forbid(unsafe_code)]

mod snapshot_common;

use core::sync::atomic::{AtomicU64, Ordering};
use rvisor_blob::{BlobId, BlobStore, MemoryStore};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_table::{QuiescenceDomain, TableSet};
use rvisor_kernel_task::{ClockRebase, StopTheWorldCoordinator, TaskTables};
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{
    CaptureInput, CaptureOptions, RestoreInput, RestoreOptions, SchemaRegistry, SnapshotEngine,
    SnapshotLineage, address_space_object_id,
};
use snapshot_common::{MockPlatform, PAGE_SIZE_U64, page_pattern, rw_prot, test_host};
use std::sync::Arc;

// ===========================================================================
// Test 13: Items #3 & #6 — Lazy restore WITHOUT `tree.collect_all()`, plus exact
//          lazy invalidation on `munmap`, `munmap + mmap_anonymous`, and `truncate_file`
// ===========================================================================

struct CountingBlobStore {
    inner: Arc<MemoryStore>,
    index_reads: AtomicU64,
}

impl BlobStore for CountingBlobStore {
    fn put(
        &self,
        id: &BlobId,
        data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        self.inner.put(id, data)
    }
    fn get(&self, id: &BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        if id.tag.class() == rvisor_blob::BlobClass::Index {
            self.index_reads.fetch_add(1, Ordering::Relaxed);
        }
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
fn lazy_restore_skips_full_tree_walk_and_invalidates_munmap_remap_and_truncate() {
    use rvisor_warden_snapshot::{ExtentTreeConfig, file_content_object_id};

    let _h = test_host();
    let counting = Arc::new(CountingBlobStore {
        inner: Arc::new(MemoryStore::new()),
        index_reads: AtomicU64::new(0),
    });
    let store: Arc<dyn BlobStore> = counting.clone();

    let q1 = QuiescenceDomain::new();
    let ts1 = TableSet::new(Arc::clone(&q1));
    let tasks1 = TaskTables::new(Arc::clone(&q1)).unwrap();
    let stw1 = StopTheWorldCoordinator::new();
    let mm1 = MmManager::new(
        &ts1,
        Arc::new(ExtentPool::new()),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg1 = q1.register();

    let as1 = mm1.create_address_space(&reg1).unwrap();
    let va = 0x3000_0000u64;
    let pages = 64u64;
    mm1.mmap_anonymous(
        &reg1,
        as1,
        va,
        pages * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    for p in 0..pages {
        mm1.copy_out(as1, va + p * PAGE_SIZE_U64, &page_pattern(77, p))
            .unwrap();
    }

    let fc1 = mm1.create_file_content(&reg1).unwrap();
    for p in 0..16u64 {
        mm1.write_file(fc1, p * PAGE_SIZE_U64, &page_pattern(88, p))
            .unwrap();
    }

    let mut lin1 = SnapshotLineage::new();
    let mut cap_opts = CaptureOptions::durable_full(JobId::new(1, 60), HostArch::Arm64);
    cap_opts.tree_config = ExtentTreeConfig {
        max_leaf_entries: 4,
        max_internal_children: 4,
    };
    cap_opts.blob_cap = 4 * PAGE_SIZE; // force many distinct leaf entries -> multi-level tree!
    let cap1 = CaptureInput {
        tasks: &tasks1,
        stw: &stw1,
        quiescence: &q1,
        clock_rebase: None,
        mm: Some(&mm1),
        address_spaces: &[(1, as1)],
        file_contents: &[(1, fc1)],
        tables: &[],
        secrets_provider: None,
    };
    let s1 = SnapshotEngine::capture_snapshot(&cap1, &store, cap_opts, &mut lin1, |_| {}).unwrap();
    mm1.destroy_address_space(&reg1, as1).unwrap();
    mm1.destroy_file_content(&reg1, fc1).unwrap();

    // Restore lazily WITHOUT preload_profile:
    // MUST read ONLY the 1 SnapshotManifest index blob and ZERO ExtentTreeNode blobs!
    counting.index_reads.store(0, Ordering::Release);
    let q2 = QuiescenceDomain::new();
    let ts2 = TableSet::new(Arc::clone(&q2));
    let tasks2 = TaskTables::new(Arc::clone(&q2)).unwrap();
    let stw2 = StopTheWorldCoordinator::new();
    let mm2 = MmManager::new(
        &ts2,
        Arc::new(ExtentPool::new()),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg2 = q2.register();
    let sr = SchemaRegistry::new();
    let clk2 = ClockRebase::new();
    let mut restored = {
        let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
        let mut r_in = RestoreInput {
            schema_registry: &sr,
            clock_rebase: &clk2,
            tasks: None,
            mm: Some(&mm2),
            thread: Some(&reg2),
            deferred: None,
            tables: &mut empty_tables,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let mut r_opts = RestoreOptions::resume(1);
        r_opts.fetch_unit_pages = 1;
        SnapshotEngine::restore_snapshot(&store, &s1.manifest_id, r_opts, &mut r_in).unwrap()
    };

    assert_eq!(
        counting.index_reads.load(Ordering::Acquire),
        1,
        "lazy restore without preload must read ONLY the manifest (0 ExtentTreeNode walks!)"
    );
    assert_eq!(
        restored.extent_tree.as_ref().unwrap().cached_node_count(),
        0,
        "restore_snapshot must NOT eagerly call tree.collect_all()"
    );
    assert!(
        restored.lineage.clean_pages.is_empty(),
        "restore_snapshot must NOT populate an eager per-page HashMap"
    );

    let as2 = restored.restored_spaces[0].1;
    let fc2 = restored.restored_files[0].1;

    // 1. Read-only fault page 2 (must match base via on-demand false-dirt check: 0 data uploaded!).
    let mut tmp = [0u8; PAGE_SIZE];
    mm2.copy_in(as2, va + 2 * PAGE_SIZE_U64, &mut tmp).unwrap();
    assert_eq!(tmp, page_pattern(77, 2));

    // 2. Partial munmap of unfaulted lazy pages [4..8).
    mm2.munmap(&reg2, as2, va + 4 * PAGE_SIZE_U64, 4 * PAGE_SIZE_U64)
        .unwrap();

    // 3. Unmap unfaulted lazy pages [12..16) AND immediately map a brand-new anonymous VMA
    //    at the exact same VA, writing ONLY page 14 (leaving 12, 13, 15 untouched zero!).
    mm2.munmap(&reg2, as2, va + 12 * PAGE_SIZE_U64, 4 * PAGE_SIZE_U64)
        .unwrap();
    mm2.mmap_anonymous(
        &reg2,
        as2,
        va + 12 * PAGE_SIZE_U64,
        4 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    let new_p14 = page_pattern(999, 14);
    mm2.copy_out(as2, va + 14 * PAGE_SIZE_U64, &new_p14)
        .unwrap();

    // 4. Truncate lazily restored FileContent down to 4 pages, then regrow back to 16 pages!
    mm2.truncate_file(fc2, 4 * PAGE_SIZE_U64).unwrap();
    mm2.truncate_file(fc2, 16 * PAGE_SIZE_U64).unwrap();

    // Capture Delta S2 AND Full S3!
    let cap2 = CaptureInput {
        tasks: &tasks2,
        stw: &stw2,
        quiescence: &q2,
        clock_rebase: None,
        mm: Some(&mm2),
        address_spaces: &[(1, as2)],
        file_contents: &[(1, fc2)],
        tables: &[],
        secrets_provider: None,
    };
    let s2_delta = SnapshotEngine::capture_snapshot(
        &cap2,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 60), HostArch::Arm64),
        &mut restored.lineage,
        |_| {},
    )
    .unwrap();
    // Only page 14 (4 KiB) should be uploaded as new data; read-only page 2 must be false-dirt skipped!
    assert_eq!(s2_delta.stats.memory_data_bytes_written, PAGE_SIZE_U64);
    assert_eq!(s2_delta.stats.false_dirty_pages, 1);

    let s3_full = SnapshotEngine::capture_snapshot(
        &cap2,
        &store,
        CaptureOptions::durable_full(JobId::new(1, 60), HostArch::Arm64),
        &mut restored.lineage,
        |_| {},
    )
    .unwrap();

    // Verify BOTH s2_delta and s3_full in the extent tree!
    let base_page = va / PAGE_SIZE_U64;
    let as_oid = address_space_object_id(1);
    let fc_oid = file_content_object_id(1);
    for snap in [&s2_delta, &s3_full] {
        let reader = rvisor_warden_snapshot::ExtentTreeReader::new(
            Arc::clone(&store),
            snap.manifest.memory_tree_root.unwrap(),
        );
        // Unmapped [4..8) MUST be absent!
        for p in 4..8u64 {
            assert!(
                reader.lookup_page(as_oid, base_page + p).unwrap().is_none(),
                "unmapped lazy page {p} must be removed"
            );
        }
        // Remapped anonymous pages 12, 13, 15 MUST NOT resurrect old S1 data!
        for p in [12u64, 13, 15] {
            assert!(
                reader
                    .read_page_bytes(as_oid, base_page + p)
                    .unwrap()
                    .is_none(),
                "remapped fresh anonymous page {p} must be zero/absent, not stale S1 data"
            );
        }
        // Newly written page 14 has exact new bytes!
        assert_eq!(
            reader
                .read_page_bytes(as_oid, base_page + 14)
                .unwrap()
                .unwrap()
                .as_slice(),
            new_p14.as_slice()
        );
        // Untouched lazy pages outside [4..8) and [12..16) remain intact!
        for p in [0u64, 2, 3, 8, 11, 16, 63] {
            assert_eq!(
                reader
                    .read_page_bytes(as_oid, base_page + p)
                    .unwrap()
                    .unwrap()
                    .as_slice(),
                page_pattern(77, p).as_slice()
            );
        }
        // FileContent [0..4) intact; truncated+regrown [4..16) MUST NOT resurrect pre-truncate bytes!
        for p in 0..4u64 {
            assert_eq!(
                reader
                    .read_page_bytes(fc_oid, p)
                    .unwrap()
                    .unwrap()
                    .as_slice(),
                page_pattern(88, p).as_slice()
            );
        }
        for p in 4..16u64 {
            assert!(
                reader.read_page_bytes(fc_oid, p).unwrap().is_none(),
                "truncated+regrown file page {p} must not resurrect stale S1 bytes"
            );
        }
    }

    mm2.destroy_address_space(&reg2, as2).unwrap();
    mm2.destroy_file_content(&reg2, fc2).unwrap();
    for lfc in restored.lazy_backing_files {
        mm2.destroy_file_content(&reg2, lfc).unwrap();
    }
}

#[test]
fn lazy_restore_invalidates_brk_shrink() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let brk_start = 0x4000_0000u64;
    let pages = 8u64;

    let q1 = QuiescenceDomain::new();
    let ts1 = TableSet::new(Arc::clone(&q1));
    let tasks1 = TaskTables::new(Arc::clone(&q1)).unwrap();
    let stw1 = StopTheWorldCoordinator::new();
    let mm1 = MmManager::new(
        &ts1,
        Arc::new(ExtentPool::new()),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg1 = q1.register();
    let as1 = mm1.create_address_space(&reg1).unwrap();
    mm1.init_brk(as1, brk_start).unwrap();
    mm1.brk(&reg1, as1, brk_start + pages * PAGE_SIZE_U64)
        .unwrap();
    for p in 0..pages {
        mm1.copy_out(as1, brk_start + p * PAGE_SIZE_U64, &page_pattern(55, p))
            .unwrap();
    }
    let mut lin1 = SnapshotLineage::new();
    let cap1 = CaptureInput {
        tasks: &tasks1,
        stw: &stw1,
        quiescence: &q1,
        clock_rebase: None,
        mm: Some(&mm1),
        address_spaces: &[(1, as1)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let s1 = SnapshotEngine::capture_snapshot(
        &cap1,
        &store,
        CaptureOptions::durable_full(JobId::new(1, 61), HostArch::Arm64),
        &mut lin1,
        |_| {},
    )
    .unwrap();
    mm1.destroy_address_space(&reg1, as1).unwrap();

    let q2 = QuiescenceDomain::new();
    let ts2 = TableSet::new(Arc::clone(&q2));
    let tasks2 = TaskTables::new(Arc::clone(&q2)).unwrap();
    let stw2 = StopTheWorldCoordinator::new();
    let mm2 = MmManager::new(
        &ts2,
        Arc::new(ExtentPool::new()),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg2 = q2.register();
    let sr = SchemaRegistry::new();
    let clk2 = ClockRebase::new();
    let mut restored = {
        let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
        let mut r_in = RestoreInput {
            schema_registry: &sr,
            clock_rebase: &clk2,
            tasks: None,
            mm: Some(&mm2),
            thread: Some(&reg2),
            deferred: None,
            tables: &mut empty_tables,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let mut r_opts = RestoreOptions::resume(1);
        r_opts.fetch_unit_pages = 1;
        SnapshotEngine::restore_snapshot(&store, &s1.manifest_id, r_opts, &mut r_in).unwrap()
    };
    let as2 = restored.restored_spaces[0].1;

    // Shrink the unfaulted lazy heap to 2 pages, grow it back, and write only page 5.
    mm2.brk(&reg2, as2, brk_start + 2 * PAGE_SIZE_U64).unwrap();
    mm2.brk(&reg2, as2, brk_start + pages * PAGE_SIZE_U64)
        .unwrap();
    let new_p5 = page_pattern(555, 5);
    mm2.copy_out(as2, brk_start + 5 * PAGE_SIZE_U64, &new_p5)
        .unwrap();
    let mut tmp = [0u8; PAGE_SIZE];
    mm2.copy_in(as2, brk_start + 3 * PAGE_SIZE_U64, &mut tmp)
        .unwrap();
    assert_eq!(tmp, [0u8; PAGE_SIZE], "regrown heap reads zero");

    let cap2 = CaptureInput {
        tasks: &tasks2,
        stw: &stw2,
        quiescence: &q2,
        clock_rebase: None,
        mm: Some(&mm2),
        address_spaces: &[(1, as2)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let mut snaps = Vec::new();
    for opts in [
        CaptureOptions::durable_delta(JobId::new(1, 61), HostArch::Arm64),
        CaptureOptions::durable_full(JobId::new(1, 61), HostArch::Arm64),
    ] {
        snaps.push(
            SnapshotEngine::capture_snapshot(&cap2, &store, opts, &mut restored.lineage, |_| {})
                .unwrap(),
        );
    }
    let base_page = brk_start / PAGE_SIZE_U64;
    let as_oid = address_space_object_id(1);
    for snap in &snaps {
        let reader = rvisor_warden_snapshot::ExtentTreeReader::new(
            Arc::clone(&store),
            snap.manifest.memory_tree_root.unwrap(),
        );
        for p in 0..2u64 {
            assert_eq!(
                reader.read_page_bytes(as_oid, base_page + p).unwrap(),
                Some(page_pattern(55, p).to_vec()),
                "heap page {p} below the shrink point keeps its contents"
            );
        }
        for p in [2u64, 3, 4, 6, 7] {
            assert!(
                reader
                    .read_page_bytes(as_oid, base_page + p)
                    .unwrap()
                    .is_none(),
                "heap page {p} released by brk shrink must not resurrect stale bytes"
            );
        }
        assert_eq!(
            reader.read_page_bytes(as_oid, base_page + 5).unwrap(),
            Some(new_p5.to_vec())
        );
    }

    mm2.destroy_address_space(&reg2, as2).unwrap();
    for lfc in restored.lazy_backing_files {
        mm2.destroy_file_content(&reg2, lfc).unwrap();
    }
}
