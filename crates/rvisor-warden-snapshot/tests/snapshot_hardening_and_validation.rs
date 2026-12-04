#![forbid(unsafe_code)]

mod snapshot_common;

use core::sync::atomic::{AtomicBool, Ordering};
use rvisor_blob::{BlobId, BlobStore, IndexEnvelope, MemoryStore};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_core::{CacheMode, LockLevel};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{DeviceMapping, MmConfig, MmManager};
use rvisor_kernel_table::{
    ColumnSpec, ColumnUpgradePlan, PersistError, QuiescenceDomain, TableConfig,
    TableSchemaDescriptor, TableSet,
};
use rvisor_kernel_task::{ClockRebase, StopTheWorldCoordinator, TaskHandleSet, TaskTables};
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{
    BlobProfile, CaptureInput, CaptureOptions, ExposureTracker, LogicalPageRange,
    MultiHopSchemaStep, PassPolicy, PassTrigger, RestoreInput, RestoreOptions, SchemaRegistry,
    SnapshotEngine, SnapshotError, SnapshotLineage, SnapshotManifest, SnapshotParts, TableTarget,
    address_space_object_id,
};
use snapshot_common::{
    MockPlatform, PAGE_SIZE_U64, PREV_BUILD_V1_MANIFEST, PREV_BUILD_V1_TABLE_BASE,
    PREV_BUILD_V1_TABLE_INDEX, WidgetExtraV2, WidgetExtraV3, WidgetRowV1, WidgetV1ToV2Upgrade,
    WidgetV2ToV3Upgrade, page_pattern, rw_prot, test_host,
};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

// ===========================================================================
// Test 14: Items #4 & #5 — ExtentTree hardening (MAX_TREE_DEPTH, cycles,
//          duplicate children, out-of-range child keys, uneven heights,
//          u64::MAX guards, cross-leaf overlap, full Peer JobId, chronological normalize)
// ===========================================================================

struct CyclicOverlayStore {
    inner: MemoryStore,
    override_id: BlobId,
    override_bytes: Vec<u8>,
}

impl BlobStore for CyclicOverlayStore {
    fn put(
        &self,
        id: &BlobId,
        data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        self.inner.put(id, data)
    }
    fn get(&self, id: &BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        if *id == self.override_id {
            return Ok(self.override_bytes.clone());
        }
        self.inner.get(id)
    }
    fn get_index(&self, id: &BlobId) -> Result<IndexEnvelope, rvisor_blob::BlobError> {
        if *id == self.override_id {
            return IndexEnvelope::decode(&self.override_bytes);
        }
        self.inner.get_index(id)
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
fn extent_tree_hardening_validation_peer_jobid_and_chronological_normalize() {
    use rvisor_blob::{hash_data, hash_index};
    use rvisor_warden_snapshot::{
        ExtentBacking, ExtentEntry, ExtentKey, ExtentTreeConfig, ExtentTreeNode, ExtentTreeReader,
        ExtentTreeWriter, ExtentUpdate, InternalChild, MAX_TREE_DEPTH,
    };

    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let oid = address_space_object_id(1);

    // 1. ExtentBacking::Peer encodes & decodes full 80-bit JobId losslessly (shard + sequence)!
    let peer_job = JobId::new(0xBEEF, 0x1234_5678_9ABC_DEF0);
    let peer_entry = ExtentEntry::new(
        oid,
        42,
        2,
        ExtentBacking::Peer {
            worker_id: 0x7777,
            job_id: peer_job,
            placement_epoch: 9,
            extent_id: 55,
            start_page: 3,
            len: (2 * PAGE_SIZE) as u32,
        },
    );
    let peer_env = ExtentTreeNode::Leaf(vec![peer_entry])
        .to_envelope()
        .unwrap();
    let peer_dec = ExtentTreeNode::from_envelope(&peer_env).unwrap();
    assert_eq!(peer_dec, ExtentTreeNode::Leaf(vec![peer_entry]));

    let mut unsupported = peer_env;
    unsupported.payload[4..6].copy_from_slice(&0u16.to_le_bytes());
    assert!(matches!(
        ExtentTreeNode::from_envelope(&unsupported),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // 2. Duplicate child BlobIds inside an Internal node MUST be rejected on encode & decode!
    let (leaf_a, _) = ExtentTreeNode::Leaf(vec![ExtentEntry::new(
        oid,
        0,
        1,
        ExtentBacking::Zero {
            len: PAGE_SIZE as u32,
        },
    )])
    .store_to(store.as_ref())
    .unwrap();
    let dup_internal = ExtentTreeNode::Internal(vec![
        InternalChild {
            first_key: ExtentKey::new(oid, 0),
            child: leaf_a,
        },
        InternalChild {
            first_key: ExtentKey::new(oid, 10),
            child: leaf_a,
        },
    ]);
    assert!(matches!(
        dup_internal.to_envelope(),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // 3. Cross-leaf overlap in `build_from_sorted` MUST be rejected!
    let b0 = hash_data(b"cross-leaf-blob");
    let small_cfg = ExtentTreeConfig {
        max_leaf_entries: 4,
        max_internal_children: 4,
    };
    let writer = ExtentTreeWriter::new(store.as_ref(), small_cfg).unwrap();
    let overlapping_cross_leaf = vec![
        ExtentEntry::new(oid, 0, 1, ExtentBacking::Zero { len: 4096 }),
        ExtentEntry::new(oid, 2, 1, ExtentBacking::Zero { len: 4096 }),
        ExtentEntry::new(oid, 4, 1, ExtentBacking::Zero { len: 4096 }),
        ExtentEntry::new(oid, 10, 10, ExtentBacking::Zero { len: 40960 }), // ends at 20
        ExtentEntry::new(oid, 15, 2, ExtentBacking::Zero { len: 8192 }), // starts in leaf 2 at 15 < 20!
    ];
    assert!(matches!(
        writer.build_from_sorted(&overlapping_cross_leaf),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // 4. Reject tree exceeding MAX_TREE_DEPTH!
    let mut deep_id = leaf_a;
    for _ in 0..MAX_TREE_DEPTH {
        let (next_id, _) = ExtentTreeNode::Internal(vec![InternalChild {
            first_key: ExtentKey::new(oid, 0),
            child: deep_id,
        }])
        .store_to(store.as_ref())
        .unwrap();
        deep_id = next_id;
    }
    let deep_reader = ExtentTreeReader::new(Arc::clone(&store), deep_id);
    assert!(matches!(
        deep_reader.lookup_page(oid, 0),
        Err(SnapshotError::InvalidExtentTree(_))
    ));
    assert!(matches!(
        deep_reader.collect_all(),
        Err(SnapshotError::InvalidExtentTree(_))
    ));
    assert!(matches!(
        deep_reader.height(),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // 5. Reject cycle (self-loop root)!
    let fake_root = hash_index(b"synthetic-cyclic-root");
    let cyclic_env = ExtentTreeNode::Internal(vec![InternalChild {
        first_key: ExtentKey::new(oid, 0),
        child: fake_root,
    }])
    .to_envelope()
    .unwrap();
    let cyclic_store: Arc<dyn BlobStore> = Arc::new(CyclicOverlayStore {
        inner: MemoryStore::new(),
        override_id: fake_root,
        override_bytes: cyclic_env.encode().unwrap(),
    });
    let cyclic_reader = ExtentTreeReader::new(cyclic_store, fake_root);
    assert!(matches!(
        cyclic_reader.lookup_page(oid, 0),
        Err(SnapshotError::InvalidExtentTree(_))
    ));
    assert!(matches!(
        cyclic_reader.collect_all(),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // 6. Reject out-of-range child keys (leaf entry extending past next sibling separator)!
    let (bad_left_leaf, _) = ExtentTreeNode::Leaf(vec![ExtentEntry::new(
        oid,
        0,
        20, // extends to page 20 > right child first_key 10!
        ExtentBacking::Zero { len: 20 * 4096 },
    )])
    .store_to(store.as_ref())
    .unwrap();
    let (right_leaf, _) = ExtentTreeNode::Leaf(vec![ExtentEntry::new(
        oid,
        10,
        2,
        ExtentBacking::Zero { len: 8192 },
    )])
    .store_to(store.as_ref())
    .unwrap();
    let (bad_bounds_root, _) = ExtentTreeNode::Internal(vec![
        InternalChild {
            first_key: ExtentKey::new(oid, 0),
            child: bad_left_leaf,
        },
        InternalChild {
            first_key: ExtentKey::new(oid, 10),
            child: right_leaf,
        },
    ])
    .store_to(store.as_ref())
    .unwrap();
    let bad_bounds_reader = ExtentTreeReader::new(Arc::clone(&store), bad_bounds_root);
    assert!(matches!(
        bad_bounds_reader.lookup_page(oid, 5),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // 7. Read branches of unequal height.
    let (deep_right_internal, _) = ExtentTreeNode::Internal(vec![InternalChild {
        first_key: ExtentKey::new(oid, 10),
        child: right_leaf,
    }])
    .store_to(store.as_ref())
    .unwrap();
    let (non_uniform_root, _) = ExtentTreeNode::Internal(vec![
        InternalChild {
            first_key: ExtentKey::new(oid, 0),
            child: leaf_a,
        },
        InternalChild {
            first_key: ExtentKey::new(oid, 10),
            child: deep_right_internal,
        },
    ])
    .store_to(store.as_ref())
    .unwrap();
    let non_uniform_reader = ExtentTreeReader::new(Arc::clone(&store), non_uniform_root);
    assert_eq!(non_uniform_reader.collect_all().unwrap().len(), 2);

    // 8. u64::MAX arithmetic guards + uniform height preservation across multi-level deletion!
    let entries_h3: Vec<ExtentEntry> = (0..32u64)
        .map(|i| {
            ExtentEntry::new(
                oid,
                i * 4,
                2,
                ExtentBacking::Blob {
                    blob_id: b0,
                    blob_offset: (i as u32) * 8192,
                    len: 8192,
                },
            )
        })
        .collect();
    let (root_h3, st_h3) = writer.build_from_sorted(&entries_h3).unwrap();
    assert_eq!(st_h3.tree_height, 3);
    // Delete entries 0..12 so left subtree collapses to 1 leaf while right subtree stays height 2 ->
    // writer MUST preserve uniform B-tree height so `collect_all` succeeds!
    let (root_after_del, _) = writer
        .apply_updates(Some(root_h3), &[ExtentUpdate::remove(oid, 0, 12 * 4)])
        .unwrap();
    let reader_after_del = ExtentTreeReader::new(Arc::clone(&store), root_after_del);
    assert_eq!(reader_after_del.collect_all().unwrap().len(), 20);
    // u64::MAX lookups never panic or wrap!
    assert_eq!(
        reader_after_del.read_page_bytes(oid, u64::MAX).unwrap(),
        None
    );
    assert!(matches!(
        reader_after_del.lookup_range(oid, u64::MAX, 1),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // 9. Chronological overlapping `normalize_updates`:
    //    seq 0: [5..10) -> blob A
    //    seq 1: [0..20) -> blob B  (later update starts EARLIER — must overwrite seq 0!)
    //    seq 2: [3..7)  -> remove  (carves hole out of B)
    //    seq 3: [6..12) -> blob C  (overlaps hole [6..7) and B [7..12))
    let blob_a = hash_data(b"blob-A");
    let blob_b = hash_data(b"blob-B");
    let blob_c = hash_data(b"blob-C");
    let batch = [
        ExtentUpdate::set(
            oid,
            5,
            5,
            ExtentBacking::Blob {
                blob_id: blob_a,
                blob_offset: 0,
                len: 5 * 4096,
            },
        ),
        ExtentUpdate::set(
            oid,
            0,
            20,
            ExtentBacking::Blob {
                blob_id: blob_b,
                blob_offset: 0,
                len: 20 * 4096,
            },
        ),
        ExtentUpdate::remove(oid, 3, 4),
        ExtentUpdate::set(
            oid,
            6,
            6,
            ExtentBacking::Blob {
                blob_id: blob_c,
                blob_offset: 0,
                len: 6 * 4096,
            },
        ),
    ];
    let (norm_root, _) = writer.apply_updates(None, &batch).unwrap();
    let norm_reader = ExtentTreeReader::new(Arc::clone(&store), norm_root);
    let all = norm_reader.collect_all().unwrap();
    assert_eq!(
        all,
        vec![
            ExtentEntry::new(
                oid,
                0,
                3,
                ExtentBacking::Blob {
                    blob_id: blob_b,
                    blob_offset: 0,
                    len: 3 * 4096,
                }
            ),
            ExtentEntry::new(
                oid,
                6,
                6,
                ExtentBacking::Blob {
                    blob_id: blob_c,
                    blob_offset: 0,
                    len: 6 * 4096,
                }
            ),
            ExtentEntry::new(
                oid,
                12,
                8,
                ExtentBacking::Blob {
                    blob_id: blob_b,
                    blob_offset: 12 * 4096,
                    len: 8 * 4096,
                }
            ),
        ]
    );
}

// ===========================================================================
// Test 15: Items #7, #8, #9, #10, #11, #12 — blob_cap alignment, TableImageIndex
//          allocation cap, ChainedTableUpgrade real target schema & OOB error,
//          64-bit BlobProfile budget, O(resident) sparse 1 GiB STW capture,
//          and ExposureTracker zero-exposure guard
// ===========================================================================

struct OobDirectUpgrade;

impl MultiHopSchemaStep for OobDirectUpgrade {
    fn plan(
        &self,
        _source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        Ok(vec![
            ColumnUpgradePlan::DirectFromSource {
                source_col_idx: 99
            };
            target.columns.len()
        ])
    }
}

#[test]
fn hardening_blob_cap_table_cap_schema_profile_sparse_stw_and_exposure() {
    use rvisor_blob::{BlobSlice, hash_data};
    use rvisor_warden_snapshot::{
        ExtentBacking, ExtentEntry, ExtentTreeConfig, ExtentTreeReader, ExtentTreeWriter,
        MAX_TABLE_IMAGE_BYTES, MAX_TABLE_IMAGE_SLICES, TableImageIndex, TablePersistMode,
        file_content_object_id,
    };

    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    // --- Item #7: Misaligned or undersized `blob_cap` rejected cleanly ---
    let q = QuiescenceDomain::new();
    let ts = TableSet::new(Arc::clone(&q));
    let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let mm = MmManager::new(
        &ts,
        Arc::new(ExtentPool::new()),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg = q.register();
    let cap_in = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &q,
        clock_rebase: None,
        mm: Some(&mm),
        address_spaces: &[],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let lin = SnapshotLineage::new();
    for bad_cap in [0usize, 1024, 4095, 5000, 8193] {
        let mut opts = CaptureOptions::durable_delta(JobId::new(1, 70), HostArch::Arm64);
        opts.blob_cap = bad_cap;
        let err = SnapshotEngine::prepare_snapshot_stw(&cap_in, opts, &lin, |_| {});
        assert!(
            matches!(err, Err(SnapshotError::InvalidArgument(_))),
            "blob_cap {bad_cap} must be rejected"
        );
    }

    // --- Item #8: `TableImageIndex::read_blob_slices` rejects oversized allocation cap ---
    let fake_blob = hash_data(b"oversized-table-slice");
    let oversized_slices: Vec<BlobSlice> = (0..((MAX_TABLE_IMAGE_BYTES / (4 * 1024 * 1024)) + 2))
        .map(|_| BlobSlice {
            blob_id: fake_blob,
            offset: 0,
            len: 4 * 1024 * 1024,
        })
        .collect();
    let bad_idx = TableImageIndex {
        table_name: "evil".into(),
        kind_id: 1,
        schema_version: 1,
        schema_digest: 1,
        persist_mode: TablePersistMode::Full,
        base_slices: oversized_slices,
        delta_layers: Vec::new(),
    };
    assert!(matches!(
        bad_idx.load_base_bytes(store.as_ref()),
        Err(SnapshotError::InvalidManifest(_))
    ));
    // The write path refuses what restore would refuse, before any blob is written.
    let blobs_before = store.list(None).unwrap().len();
    assert!(matches!(
        bad_idx.store_to(store.as_ref()),
        Err(SnapshotError::InvalidManifest(_))
    ));
    let full_chain = TableImageIndex {
        base_slices: vec![
            BlobSlice {
                blob_id: fake_blob,
                offset: 0,
                len: 1,
            };
            MAX_TABLE_IMAGE_SLICES
        ],
        ..bad_idx.clone()
    };
    assert!(matches!(
        full_chain.append_delta(store.as_ref(), 4096, &[1u8]),
        Err(SnapshotError::InvalidManifest(_))
    ));
    assert_eq!(store.list(None).unwrap().len(), blobs_before);

    // --- Item #9: ChainedTableUpgrade uses real target schema without final `target_schema`
    //     AND returns Err (never panics) on out-of-bounds `DirectFromSource` ---
    {
        let (_base_id, _) = store.put_data(PREV_BUILD_V1_TABLE_BASE).unwrap();
        let idx_env = IndexEnvelope::decode(PREV_BUILD_V1_TABLE_INDEX).unwrap();
        let (_idx_id, _) = store.put_index(&idx_env).unwrap();
        let man_env = IndexEnvelope::decode(PREV_BUILD_V1_MANIFEST).unwrap();
        let (v1_manifest_id, _) = store.put_index(&man_env).unwrap();

        let q_v2 = QuiescenceDomain::new();
        let ts_v2 = TableSet::new(Arc::clone(&q_v2));
        let table_v2 = ts_v2.create_table_with_schema_version::<Task>(
            TableConfig {
                chunk_shift: 4,
                ..TableConfig::small()
            },
            2,
        );
        let lock_v2 = table_v2
            .add_padded_lock_column(LockLevel::ProcessTree)
            .unwrap();
        let _ = table_v2
            .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), lock_v2.domain())
            .unwrap();
        let _ = table_v2
            .add_named_guarded_column::<WidgetExtraV2>(
                ColumnSpec::new("extra_v2"),
                lock_v2.domain(),
            )
            .unwrap();
        let v2_schema = table_v2.schema_descriptor();

        let q_v3 = QuiescenceDomain::new();
        let ts_v3 = TableSet::new(Arc::clone(&q_v3));
        let mut table_v3 = ts_v3.create_table_with_schema_version::<Task>(
            TableConfig {
                chunk_shift: 4,
                ..TableConfig::small()
            },
            3,
        );
        let lock_v3 = table_v3
            .add_padded_lock_column(LockLevel::ProcessTree)
            .unwrap();
        let c_w = table_v3
            .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), lock_v3.domain())
            .unwrap();
        let c_v2 = table_v3
            .add_named_guarded_column::<WidgetExtraV2>(
                ColumnSpec::new("extra_v2"),
                lock_v3.domain(),
            )
            .unwrap();
        let c_v3 = table_v3
            .add_named_guarded_column::<WidgetExtraV3>(
                ColumnSpec::new("extra_v3"),
                lock_v3.domain(),
            )
            .unwrap();
        let c_z = table_v3
            .add_named_guarded_column::<WidgetExtraV3>(
                ColumnSpec::new("zero_added"),
                lock_v3.domain(),
            )
            .unwrap();

        // Notice final hop `2 -> 3` has `target_schema: None`! Must still succeed using real target schema!
        let mut sr = SchemaRegistry::new();
        sr.register_multi_hop_step(
            "widgets",
            1,
            2,
            Some(v2_schema.clone()),
            Box::new(WidgetV1ToV2Upgrade),
        );
        sr.register_multi_hop_step("widgets", 2, 3, None, Box::new(WidgetV2ToV3Upgrade));
        {
            let mut tgt = TableTarget::new("widgets", &mut table_v3);
            let mut targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] = [&mut tgt];
            let mut r_in: RestoreInput<'_, MockPlatform> = RestoreInput {
                schema_registry: &sr,
                clock_rebase: &ClockRebase::new(),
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
                &v1_manifest_id,
                RestoreOptions::resume(3),
                &mut r_in,
            )
            .unwrap();
        }
        let mut rows = Vec::new();
        table_v3.for_each_live(|h| {
            let g = lock_v3.read(&table_v3, h).unwrap();
            rows.push((
                g.read(&c_w).id,
                g.read(&c_v2).scaled,
                g.read(&c_v3).tag,
                g.read(&c_z).tag,
            ));
        });
        rows.sort_unstable();
        assert_eq!(
            rows,
            vec![
                (10, 307, 10_307, 0),
                (20, 607, 10_607, 0),
                (30, 907, 10_907, 0)
            ]
        );

        // Out-of-bounds DirectFromSource index returns clean error (never panics).
        let q_v3_bad = QuiescenceDomain::new();
        let ts_v3_bad = TableSet::new(Arc::clone(&q_v3_bad));
        let mut table_v3_bad = ts_v3_bad.create_table_with_schema_version::<Task>(
            TableConfig {
                chunk_shift: 4,
                ..TableConfig::small()
            },
            3,
        );
        let lock_v3_bad = table_v3_bad
            .add_padded_lock_column(LockLevel::ProcessTree)
            .unwrap();
        let _ = table_v3_bad
            .add_named_guarded_column::<WidgetRowV1>(
                ColumnSpec::new("widget"),
                lock_v3_bad.domain(),
            )
            .unwrap();
        let _ = table_v3_bad
            .add_named_guarded_column::<WidgetExtraV2>(
                ColumnSpec::new("extra_v2"),
                lock_v3_bad.domain(),
            )
            .unwrap();
        let _ = table_v3_bad
            .add_named_guarded_column::<WidgetExtraV3>(
                ColumnSpec::new("extra_v3"),
                lock_v3_bad.domain(),
            )
            .unwrap();
        let _ = table_v3_bad
            .add_named_guarded_column::<WidgetExtraV3>(
                ColumnSpec::new("zero_added"),
                lock_v3_bad.domain(),
            )
            .unwrap();
        let mut bad_sr = SchemaRegistry::new();
        bad_sr.register_multi_hop_step(
            "widgets",
            1,
            2,
            Some(v2_schema),
            Box::new(OobDirectUpgrade),
        );
        bad_sr.register_multi_hop_step("widgets", 2, 3, None, Box::new(WidgetV2ToV3Upgrade));
        let mut tgt = TableTarget::new("widgets", &mut table_v3_bad);
        let mut targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] = [&mut tgt];
        let mut bad_in: RestoreInput<'_, MockPlatform> = RestoreInput {
            schema_registry: &bad_sr,
            clock_rebase: &ClockRebase::new(),
            tasks: None,
            mm: None,
            thread: None,
            deferred: None,
            tables: &mut targets,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        assert!(matches!(
            SnapshotEngine::restore_snapshot(
                &store,
                &v1_manifest_id,
                RestoreOptions::resume(3),
                &mut bad_in
            ),
            Err(SnapshotError::SchemaUpgradeFailed { .. })
        ));
    }

    // --- Item #10: 64-bit budget `(1usize << 44)` must NOT truncate to 0 pages ---
    {
        let oid = address_space_object_id(9);
        let (blob_id, _) = store.put_data(&vec![0xCDu8; 4 * PAGE_SIZE]).unwrap();
        let writer = ExtentTreeWriter::new(store.as_ref(), ExtentTreeConfig::default()).unwrap();
        let (root, _) = writer
            .build_from_sorted(&[ExtentEntry::new(
                oid,
                100,
                4,
                ExtentBacking::Blob {
                    blob_id,
                    blob_offset: 0,
                    len: (4 * PAGE_SIZE) as u32,
                },
            )])
            .unwrap();
        let tree = ExtentTreeReader::new(Arc::clone(&store), root);
        let prof = BlobProfile::new("huge-budget", vec![LogicalPageRange::new(oid, 100, 4)]);
        let huge_budget = 1usize << 44; // `(1usize << 44) / 4096 == 1 << 32` -> previously truncated to 0!
        let resolved = prof.resolve(&tree, huge_budget).unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].page_count, 4);
    }

    // --- Item #11: O(resident) STW capture across 1 GiB sparse VMA + 1 GiB sparse FileContent ---
    {
        let as_h = mm.create_address_space(&reg).unwrap();
        let va = 0x4000_0000u64;
        let one_gib = 1024u64 * 1024 * 1024;
        mm.mmap_anonymous(
            &reg,
            as_h,
            va,
            one_gib,
            rw_prot(),
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
        let p_first = page_pattern(111, 0);
        let p_last = page_pattern(111, 1);
        mm.copy_out(as_h, va, &p_first).unwrap();
        mm.copy_out(as_h, va + one_gib - PAGE_SIZE_U64, &p_last)
            .unwrap();

        let fc = mm.create_file_content_with_size(&reg, one_gib).unwrap();
        let f_last = page_pattern(222, 0);
        mm.write_file(fc, one_gib - PAGE_SIZE_U64, &f_last).unwrap();

        let sparse_in = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &q,
            clock_rebase: None,
            mm: Some(&mm),
            address_spaces: &[(1, as_h)],
            file_contents: &[(1, fc)],
            tables: &[],
            secrets_provider: None,
        };
        let mut sparse_lin = SnapshotLineage::new();
        let t0 = Instant::now();
        let snap = SnapshotEngine::capture_snapshot(
            &sparse_in,
            &store,
            CaptureOptions::durable_delta(JobId::new(1, 71), HostArch::Arm64),
            &mut sparse_lin,
            |_| {},
        )
        .unwrap();
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "O(resident) capture over 2 GiB of sparse holes took {:?}",
            t0.elapsed()
        );
        assert_eq!(snap.stats.memory_data_bytes_written, 3 * PAGE_SIZE_U64);

        let reader =
            ExtentTreeReader::new(Arc::clone(&store), snap.manifest.memory_tree_root.unwrap());
        let base_p = va / PAGE_SIZE_U64;
        let last_p = (va + one_gib - PAGE_SIZE_U64) / PAGE_SIZE_U64;
        assert_eq!(
            reader
                .read_page_bytes(address_space_object_id(1), base_p)
                .unwrap()
                .unwrap()
                .as_slice(),
            p_first.as_slice()
        );
        assert_eq!(
            reader
                .read_page_bytes(address_space_object_id(1), last_p)
                .unwrap()
                .unwrap()
                .as_slice(),
            p_last.as_slice()
        );
        assert_eq!(
            reader
                .read_page_bytes(file_content_object_id(1), (one_gib / PAGE_SIZE_U64) - 1)
                .unwrap()
                .unwrap()
                .as_slice(),
            f_last.as_slice()
        );

        mm.destroy_address_space(&reg, as_h).unwrap();
        mm.destroy_file_content(&reg, fc).unwrap();
    }

    // --- Item #12: ExposureTracker `exposure > 0` guard when budget == 0 ---
    {
        // `reclaim_notice_ms <= reclaim_reserve_ms` -> drain_exposure_budget_bytes() == Some(0).
        let zero_budget_policy =
            PassPolicy::spot_default(60_000, 0).with_spot_drain_budget(10_000, 10_000, 15_000);
        assert_eq!(zero_budget_policy.drain_exposure_budget_bytes(), Some(0));
        let mut tracker = ExposureTracker::new(zero_budget_policy, 0);
        assert!(
            tracker.is_within_budget(),
            "zero exposure must remain within budget even when drain budget is 0"
        );
        assert_eq!(tracker.evaluate_trigger(1_000_000), PassTrigger::None);

        // Once exposure > 0, budget == 0 immediately triggers ExposureBudgetExceeded!
        tracker.record_dirty_bytes(1);
        assert!(!tracker.is_within_budget());
        assert_eq!(
            tracker.evaluate_trigger(1_000_000),
            PassTrigger::ExposureBudgetExceeded {
                exposure_bytes: 1,
                budget_bytes: 0,
            }
        );
    }
}

// ===========================================================================
// Issue #268: the live task's signal state reaches the manifest
// ===========================================================================

#[test]
fn live_task_signal_state_is_captured_and_refused_when_it_cannot_be() {
    use rvisor_kernel_abi::signal::{
        KernelSigAction, SA_ONSTACK, SA_RESTORER, SIG_BLOCK, SIGKILL, SIGTERM, SIGUSR1, SigInfo,
        SigSet,
    };

    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let q = QuiescenceDomain::new();
    let ts = TableSet::new(Arc::clone(&q));
    let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
    let stw = StopTheWorldCoordinator::new();
    let mm = MmManager::new(
        &ts,
        Arc::new(ExtentPool::new()),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg = q.register();
    let va = 0x4000_0000u64;
    let as_h = mm.create_address_space(&reg).unwrap();
    mm.mmap_anonymous(
        &reg,
        as_h,
        va,
        PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    mm.copy_out(as_h, va, &[7u8; PAGE_SIZE]).unwrap();

    let init = tasks
        .spawn_init_process(
            &reg,
            TaskHandleSet {
                address_space: as_h,
                ..TaskHandleSet::default()
            },
        )
        .unwrap();
    let tg = init.thread_group;
    let mut owner = init.owner;
    let term = KernelSigAction {
        handler: 0x40_1000,
        flags: SA_RESTORER | SA_ONSTACK,
        restorer: 0x40_2000,
        mask: SigSet::of(SIGUSR1),
    };
    tasks.sigaction(tg, SIGTERM, Some(term), &reg).unwrap();
    tasks
        .sigprocmask(&mut owner, SIG_BLOCK, Some(SigSet::of(SIGUSR1)))
        .unwrap();
    tasks
        .queue_task_signal(init.task, SIGUSR1, SigInfo::default(), &reg)
        .unwrap();
    let rt_info = SigInfo {
        code: -1,
        fields: [0x5A; 112],
        ..SigInfo::default()
    };
    tasks
        .sigprocmask(&mut owner, SIG_BLOCK, Some(SigSet::of(40)))
        .unwrap();
    tasks.queue_group_signal(tg, 40, rt_info, &reg).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let runner = {
        let (tasks, q, stop) = (Arc::clone(&tasks), Arc::clone(&q), Arc::clone(&stop));
        thread::spawn(move || {
            let mut reg = q.register();
            while !stop.load(Ordering::Acquire) {
                let (o, _) = tasks.park_if_stop_requested(owner, &mut reg);
                owner = o;
                thread::sleep(Duration::from_micros(200));
            }
            tasks.exit_task(owner, 0, &reg);
        })
    };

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
    let job = JobId::new(1, 268);
    let committed = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_full(job, HostArch::Arm64),
        &mut SnapshotLineage::new(),
        |_| {},
    )
    .unwrap();
    let manifest = SnapshotManifest::load(store.as_ref(), &committed.manifest_id).unwrap();
    assert_eq!(manifest, committed.manifest);
    assert_eq!(
        manifest.parts,
        SnapshotParts::MEMORY,
        "no table images or filesystem roots were given, so FILESYSTEM is not claimed"
    );
    let [task] = manifest.live_tasks.as_slice() else {
        panic!("one live task, got {:?}", manifest.live_tasks.len());
    };
    assert_eq!(
        task.private_state.blocked_mask,
        SigSet::of(SIGUSR1).0 | SigSet::of(40).0
    );
    let process = &task.process;
    assert_eq!(process.actions.len(), 1);
    assert_eq!(process.actions[0].0, SIGTERM);
    assert_eq!(process.actions[0].1.to_abi(), term);
    assert_eq!(
        process
            .task_pending
            .iter()
            .map(|i| i.signo)
            .collect::<Vec<_>>(),
        [SIGUSR1]
    );
    let [group] = process.group_pending.as_slice() else {
        panic!("one group signal, got {:?}", process.group_pending);
    };
    assert_eq!(
        (group.signo, group.code, group.fields),
        (40, -1, [0x5A; 112])
    );

    let mut v1 = manifest.clone();
    v1.format_version = 1;
    assert!(
        matches!(v1.validate(), Err(SnapshotError::InvalidManifest(ref m)) if m.contains("version 1")),
        "{:?}",
        v1.validate()
    );
    let mut env = manifest.to_envelope().unwrap();
    env.payload[4..6].copy_from_slice(&1u16.to_le_bytes());
    assert!(matches!(
        SnapshotManifest::from_envelope(&env),
        Err(SnapshotError::InvalidManifest(ref m)) if m.contains("version 1")
    ));

    tasks
        .queue_group_signal(tg, SIGKILL, SigInfo::default(), &reg)
        .unwrap();
    let refused = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_full(job, HostArch::Arm64),
        &mut SnapshotLineage::new(),
        |_| {},
    );
    assert!(
        matches!(refused, Err(SnapshotError::UnsupportedTaskState(_))),
        "{:?}",
        refused.map(|c| c.manifest_id)
    );
    assert!(!stw.is_world_stopped());

    stop.store(true, Ordering::Release);
    runner.join().unwrap();
    mm.destroy_address_space(&reg, as_h).unwrap();
}

#[test]
fn snapshot_and_in_memory_fork_refuse_an_address_space_with_a_device_mapping() {
    let _h = test_host();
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
    let hold: Arc<dyn Send + Sync> = Arc::new(());
    let device = DeviceMapping {
        device_id: 3,
        offset: 0,
        cache_mode: CacheMode::Uncached,
        path: Some(Arc::from("/dev/nvidia0")),
        io: None,
        hold: Arc::clone(&hold),
    };
    let va = 0x7000_0000u64;
    let flags = MAP_SHARED | MAP_FIXED;
    mm.mmap_device(
        &reg,
        as_h,
        va,
        2 * PAGE_SIZE_U64,
        rw_prot(),
        flags,
        true,
        device,
    )
    .unwrap();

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
    let opts = CaptureOptions::durable_delta(JobId::new(1, 31), HostArch::Arm64);
    let lineage = SnapshotLineage::new();
    let refused = SnapshotEngine::prepare_snapshot_stw(&input, opts, &lineage, |_| {});
    assert!(
        matches!(&refused, Err(SnapshotError::InvalidArgument(m)) if m.contains("device mapping")),
        "{:?}",
        refused.err()
    );
    assert!(!stw.is_world_stopped());

    let forked = SnapshotEngine::fork_in_memory(
        &mm,
        &tasks,
        &stw,
        &q,
        &reg,
        None,
        &[(1, as_h)],
        &[],
        JobId::new(1, 501),
        None,
        Duration::from_secs(2),
        None,
        &[],
        |_| {},
    );
    assert!(
        matches!(&forked, Err(SnapshotError::InvalidArgument(m)) if m.contains("device mapping"))
    );
    assert!(!stw.is_world_stopped());

    // Once the device mapping is gone the same space snapshots again.
    mm.munmap(&reg, as_h, va, 2 * PAGE_SIZE_U64).unwrap();
    assert_eq!(Arc::strong_count(&hold), 1);
    let opts = CaptureOptions::durable_delta(JobId::new(1, 32), HostArch::Arm64);
    assert!(SnapshotEngine::prepare_snapshot_stw(&input, opts, &lineage, |_| {}).is_ok());
    mm.destroy_address_space(&reg, as_h).unwrap();
}

#[test]
fn capture_populates_manifest_guest_cpu_and_rejects_arch_mismatch() {
    let _h = test_host();
    let q = QuiescenceDomain::new();
    let ts = TableSet::new(Arc::clone(&q));
    let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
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
    let stw = StopTheWorldCoordinator::new();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let lineage = SnapshotLineage::new();

    let spaces = [(1u64, as_h)];
    let input = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &q,
        clock_rebase: None,
        mm: Some(&mm),
        address_spaces: &spaces,
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };

    let x86_cpu =
        rvisor_warden_snapshot::GuestCpuFeatures::X86_64(rvisor_kernel_arch::x86_64::CpuFeatures {
            leaf1_edx: 1 << 26,
            clflush_size: 8,
            phys_addr_bits: 39,
            virt_addr_bits: 48,
            ..rvisor_kernel_arch::x86_64::CpuFeatures::default()
        });
    let mut opts = CaptureOptions::durable_full(JobId::new(1, 960), HostArch::X86_64);
    opts.guest_cpu = Some(x86_cpu);

    let frozen = SnapshotEngine::prepare_snapshot_stw(&input, opts, &lineage, |_| {})
        .expect("capture with matching guest_cpu arch");
    let committed = frozen.commit_to_store(&store).expect("commit snapshot");
    assert_eq!(committed.manifest.guest_cpu, Some(x86_cpu));

    let reloaded = SnapshotManifest::load(store.as_ref(), &committed.manifest_id)
        .expect("reload committed manifest");
    assert_eq!(reloaded.guest_cpu, Some(x86_cpu));

    // Cross-arch mismatch between CaptureOptions.arch and CaptureOptions.guest_cpu must be
    // rejected before stopping the world.
    let mut bad_opts = CaptureOptions::durable_full(JobId::new(1, 961), HostArch::X86_64);
    bad_opts.guest_cpu = Some(rvisor_warden_snapshot::GuestCpuFeatures::Arm64(
        rvisor_kernel_arch::arm64::CpuFeatures::default(),
    ));
    let err = SnapshotEngine::prepare_snapshot_stw(&input, bad_opts, &lineage, |_| {})
        .err()
        .expect("mismatched guest_cpu arch must fail");
    assert!(
        matches!(err, SnapshotError::InvalidManifest(_)),
        "expected InvalidManifest, got {err:?}"
    );
    assert!(!stw.is_world_stopped());

    mm.destroy_address_space(&reg, as_h).unwrap();
}
