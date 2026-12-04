//! Package S2 persistence tests: corruption rejection, OOM-bomb limits, and hardening regressions.

mod persistence_common;

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use persistence_common::{MockPersistHost, resign_snapshot_digest, router_host};
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::{Task, WaitEntry, WaitQueue};
use rvisor_kernel_table::{
    ColumnDescriptor, ColumnUpgradePlan, GlobalLock, ListHead, ListLinks, PersistError,
    QuiescenceDomain, SNAPSHOT_MAGIC, SourceRowView, Table, TableConfig, TableSchemaDescriptor,
    TableSchemaUpgrade, TableSet, inspect_snapshot, parse_base_layout,
    parse_base_layout_header_only,
};
use std::sync::Arc;

#[test]
fn s2_audit_6_lazy_header_chunk_free_state_reconstruction_and_corruption_rejection() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    let cfg = TableConfig {
        chunk_shift: 4, // 16 slots/chunk (1 bitmap word with only low 16 bits valid!)
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let src: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let src_v = src.add_named_frozen_column::<u64>("v").unwrap();
    let mut handles = Vec::new();
    for i in 0..16u64 {
        let mut d = src.alloc_draft(&thread).unwrap();
        src_v.init(&mut d, 1000 + i);
        handles.push(d.publish());
    }
    // Free scattered slots 1, 4, 7, 13 -> `chunk_free_state` bitmap has bits 1, 4, 7, 13 set!
    for idx in [1usize, 4, 7, 13] {
        assert!(src.free(&thread, handles[idx]));
    }
    src.flush_for_snapshot(&mut thread);
    let base_bytes = src.dump_full().unwrap();
    let base_layout = parse_base_layout(&base_bytes).unwrap();
    let base_src = host.mock.register_source(base_bytes.clone());

    assert_eq!(base_layout.info.chunk_free_state.len(), 1);
    assert_eq!(base_layout.info.chunk_free_state[0].free_count, 4);
    assert_eq!(
        base_layout.info.chunk_free_state[0].free_bitmap,
        vec![(1u64 << 1) | (1u64 << 4) | (1u64 << 7) | (1u64 << 13)]
    );

    // 1. Clean `restore_mapped_base` reconstructs `chunk_free[0]` directly from
    //    `chunk_free_state` -> allocating 4 slots MUST yield exact indices 1, 4, 7, 13
    //    in ascending order with `generation == 3`!
    let mut dst: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let dst_v = dst.add_named_frozen_column::<u64>("v").unwrap();
    dst.restore_mapped_base(base_src, &base_layout, &[])
        .unwrap();
    assert_eq!(dst.stats().live_rows, 12);
    assert!(dst.header_dirty_pages_for_snapshot().unwrap().is_empty());

    let mut allocated = Vec::new();
    for _ in 0..4 {
        let h = dst.alloc(&thread).unwrap();
        allocated.push(h.index);
        assert_eq!(h.generation, 3);
        assert_eq!(*dst_v.get(&thread.pin(), &dst, h).unwrap(), 0);
    }
    assert_eq!(allocated, vec![1, 4, 7, 13]);

    // 2. Corrupt `chunk_free_state` bitmap (locate the exact bitmap word inside
    //    `base_bytes` metadata) and verify BOTH popcount mismatch AND out-of-range
    //    high-bit corruption are cleanly rejected!
    let orig_word = ((1u64 << 1) | (1u64 << 4) | (1u64 << 7) | (1u64 << 13)).to_le_bytes();
    let meta_len = base_layout.info.metadata_len as usize;
    let word_pos = base_bytes[..meta_len]
        .windows(8)
        .position(|w| w == orig_word)
        .expect("locate free_bitmap word in metadata");

    // (a) Popcount mismatch (set extra in-range bit 0 -> popcount 5 != free_count 4):
    let mut bad_popcount = base_bytes.clone();
    let w_bad =
        ((1u64 << 0) | (1u64 << 1) | (1u64 << 4) | (1u64 << 7) | (1u64 << 13)).to_le_bytes();
    bad_popcount[word_pos..word_pos + 8].copy_from_slice(&w_bad);
    resign_snapshot_digest(&mut bad_popcount);
    assert!(matches!(
        parse_base_layout(&bad_popcount),
        Err(PersistError::CorruptImage(_))
    ));

    // (b) Out-of-range bit set (move bit 13 -> bit 20, keeping popcount == 4!):
    let mut bad_oob_bit = base_bytes.clone();
    let w_oob = ((1u64 << 1) | (1u64 << 4) | (1u64 << 7) | (1u64 << 20)).to_le_bytes();
    bad_oob_bit[word_pos..word_pos + 8].copy_from_slice(&w_oob);
    resign_snapshot_digest(&mut bad_oob_bit);
    assert!(matches!(
        parse_base_layout(&bad_oob_bit),
        Err(PersistError::CorruptImage(_))
    ));

    // (c) `free_count` mismatch (`free_count = 3` -> `12 + 0 + 3 != 16`):
    //     Layout right before `free_bitmap[0]` is `free_count: u32` then `word_count: u32`.
    let mut bad_count = base_bytes.clone();
    bad_count[word_pos - 8..word_pos - 4].copy_from_slice(&3u32.to_le_bytes());
    resign_snapshot_digest(&mut bad_count);
    assert!(matches!(
        parse_base_layout(&bad_count),
        Err(PersistError::CorruptImage(_))
    ));
}

#[test]
fn s2_audit_7_and_8_oom_bomb_initial_gen_dup_schema_placement_and_pre_transform_checks() {
    let _ = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    let cfg = TableConfig {
        chunk_shift: 4,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let src: Table<Task> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    let src_a = src.add_named_frozen_column::<u64>("col_a").unwrap();
    let src_b = src.add_named_frozen_column::<u64>("col_b").unwrap();
    let mut d = src.alloc_draft(&thread).unwrap();
    src_a.init(&mut d, 111);
    src_b.init(&mut d, 222);
    let _ = d.publish();
    src.flush_for_snapshot(&mut thread);

    let full_bytes = src.dump_full().unwrap();
    let base_layout = parse_base_layout(&full_bytes).unwrap();
    let delta_bytes = src.dump_dirty_delta().unwrap();

    // 1. OOM bomb in `parse_delta`: craft `hdr_page_count = u32::MAX` AND
    //    `col_delta.page_count = u32::MAX` in tiny delta buffers -> MUST fail
    //    instantaneously with `CorruptImage` without attempting multi-GiB alloc!
    {
        let delta_info = inspect_snapshot(&delta_bytes).unwrap();
        let meta_end = delta_info.metadata_len as usize;

        // (a) `hdr_page_count = u32::MAX`:
        let mut oom_hdr = delta_bytes[..meta_end].to_vec();
        oom_hdr.extend_from_slice(&1u32.to_le_bytes()); // chunk_record_count = 1
        oom_hdr.extend_from_slice(&0u32.to_le_bytes()); // chunk_idx = 0
        oom_hdr.push(0u8); // DeltaChunkMode::OverlayExisting
        oom_hdr.extend_from_slice(&u32::MAX.to_le_bytes()); // hdr_page_count = u32::MAX!
        oom_hdr.extend_from_slice(&0u32.to_le_bytes()); // col_delta_count = 0
        resign_snapshot_digest(&mut oom_hdr);

        let mut dst: Table<Task> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
        let _ = dst.add_named_frozen_column::<u64>("col_a").unwrap();
        let _ = dst.add_named_frozen_column::<u64>("col_b").unwrap();
        assert!(matches!(
            dst.restore_full_with_deltas(&full_bytes, &[&oom_hdr]),
            Err(PersistError::CorruptImage(_))
        ));

        // (b) `col_delta.page_count = u32::MAX`:
        let mut oom_col = delta_bytes[..meta_end].to_vec();
        oom_col.extend_from_slice(&1u32.to_le_bytes()); // chunk_record_count = 1
        oom_col.extend_from_slice(&0u32.to_le_bytes()); // chunk_idx = 0
        oom_col.push(0u8); // OverlayExisting
        oom_col.extend_from_slice(&0u32.to_le_bytes()); // hdr_page_count = 0
        oom_col.extend_from_slice(&1u32.to_le_bytes()); // col_delta_count = 1
        oom_col.extend_from_slice(&0u32.to_le_bytes()); // col_idx = 0
        oom_col.extend_from_slice(&u32::MAX.to_le_bytes()); // page_count = u32::MAX!
        resign_snapshot_digest(&mut oom_col);

        assert!(matches!(
            dst.restore_full_with_deltas(&full_bytes, &[&oom_col]),
            Err(PersistError::CorruptImage(_))
        ));
    }

    // 2. `initial_generation` mismatch on restore MUST return `InitialGenerationMismatch`!
    {
        let mut dst_gen2: Table<Task> = Table::with_schema_version(
            Arc::clone(&domain),
            TableConfig {
                initial_generation: 2,
                ..cfg
            },
            1,
        );
        let _ = dst_gen2.add_named_frozen_column::<u64>("col_a").unwrap();
        let _ = dst_gen2.add_named_frozen_column::<u64>("col_b").unwrap();
        assert_eq!(
            dst_gen2.restore_full(&full_bytes).unwrap_err(),
            PersistError::InitialGenerationMismatch {
                expected: 2,
                found: 0
            }
        );
    }

    // 3. `decode_schema` MUST reject duplicate column names AND duplicate `column_id`s!
    {
        // Duplicate name: replace `"col_b"` with `"col_a"` in metadata!
        let mut dup_name = full_bytes.clone();
        let pos_b = dup_name
            .windows(5)
            .position(|w| w == b"col_b")
            .expect("find col_b");
        dup_name[pos_b..pos_b + 5].copy_from_slice(b"col_a");
        resign_snapshot_digest(&mut dup_name);
        assert!(matches!(
            inspect_snapshot(&dup_name),
            Err(PersistError::CorruptImage(_))
        ));

        // Duplicate `column_id`: `col_b` descriptor starts 6 bytes before `"col_b"`
        // (`column_id: u32` = 2, then `name_len: u16` = 5, then `b"col_b"`).
        let mut dup_id = full_bytes.clone();
        assert_eq!(
            u32::from_le_bytes(dup_id[pos_b - 6..pos_b - 2].try_into().unwrap()),
            2
        );
        dup_id[pos_b - 6..pos_b - 2].copy_from_slice(&1u32.to_le_bytes());
        resign_snapshot_digest(&mut dup_id);
        assert!(matches!(
            inspect_snapshot(&dup_id),
            Err(PersistError::CorruptImage(_))
        ));
    }

    // 4. `parse_base_layout_inner` MUST reject placements overlapping metadata
    //    (`header_offset < align_up(metadata_len, page_size)` or `col_off < data_start`)
    //    AND undersized `col_len < chunk_len * elem_stride`!
    {
        let meta_len = base_layout.info.metadata_len as usize;
        // Placement table sits right at the end of metadata:
        // `present_count (4) + chunk_idx (4) + header_off (8) + header_len (4)
        //  + col0_off (8) + col0_len (4) + col1_off (8) + col1_len (4)` = 44 bytes.
        let p0_start = meta_len - (4 + 8 + 4 + 2 * (8 + 4));
        let hdr_off_pos = p0_start + 4;
        let col0_off_pos = hdr_off_pos + 12;

        // (a) `header_offset = 0` (< data_start = 4096):
        let mut bad_hdr_off = full_bytes.clone();
        bad_hdr_off[hdr_off_pos..hdr_off_pos + 8].copy_from_slice(&0u64.to_le_bytes());
        resign_snapshot_digest(&mut bad_hdr_off);
        assert!(matches!(
            parse_base_layout(&bad_hdr_off),
            Err(PersistError::CorruptImage(_))
        ));

        // (b) `col_off = 0` (< data_start = 4096):
        let mut bad_col_off = full_bytes.clone();
        bad_col_off[col0_off_pos..col0_off_pos + 8].copy_from_slice(&0u64.to_le_bytes());
        resign_snapshot_digest(&mut bad_col_off);
        assert!(matches!(
            parse_base_layout(&bad_col_off),
            Err(PersistError::CorruptImage(_))
        ));

        // (c) `col_len < chunk_len * elem_stride`: use a 1024-slot * 8 B = 8 KiB column
        //     and shrink stored `col_len` from 8192 -> 4096 (still page-aligned,
        //     but `< chunk_len * elem_stride`!):
        let big_cfg = TableConfig {
            chunk_shift: 10,
            initial_generation: 0,
            magazine_shards: 1,
            release_empty_chunks: true,
        };
        let b_src: Table<Task> = Table::new(Arc::clone(&domain), big_cfg);
        let _ = b_src.add_named_frozen_column::<u64>("big_u64").unwrap();
        let _ = b_src.alloc(&thread).unwrap();
        b_src.flush_for_snapshot(&mut thread);
        let b_bytes = b_src.dump_full().unwrap();
        let b_layout = parse_base_layout(&b_bytes).unwrap();
        assert_eq!(b_layout.chunks[0].column_offsets[0].1, 8192);
        let b_meta_len = b_layout.info.metadata_len as usize;
        let b_col_len_pos = b_meta_len - 4;
        assert_eq!(
            u32::from_le_bytes(
                b_bytes[b_col_len_pos..b_col_len_pos + 4]
                    .try_into()
                    .unwrap()
            ),
            8192
        );
        let mut bad_col_len = b_bytes.clone();
        bad_col_len[b_col_len_pos..b_col_len_pos + 4].copy_from_slice(&4096u32.to_le_bytes());
        resign_snapshot_digest(&mut bad_col_len);
        assert!(matches!(
            parse_base_layout(&bad_col_len),
            Err(PersistError::CorruptImage(_))
        ));
    }

    // 5. Validate `g != u32::MAX` AND `g >= gen_floor` BEFORE calling `hook.transform_row`!
    {
        struct CountingTransformHook {
            calls: Arc<AtomicUsize>,
        }
        impl TableSchemaUpgrade for CountingTransformHook {
            fn plan(
                &self,
                _source: &TableSchemaDescriptor,
                target: &TableSchemaDescriptor,
            ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
                Ok(vec![ColumnUpgradePlan::TransformRow; target.columns.len()])
            }

            fn transform_row(
                &self,
                _target_col_idx: usize,
                _target_col: &ColumnDescriptor,
                source_row: &SourceRowView<'_>,
                dst: &mut [u8],
            ) -> Result<(), PersistError> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                dst.copy_from_slice(source_row.column_bytes(0).unwrap());
                Ok(())
            }
        }

        // Build a table whose chunk 0 has `gen_floor == 2` (by allocating, freeing,
        // flushing, and reallocating chunk 0!).
        let gf_src: Table<Task> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
        let _ = gf_src.add_named_frozen_column::<u64>("col_a").unwrap();
        let h_old = gf_src.alloc(&thread).unwrap();
        assert!(gf_src.free(&thread, h_old));
        gf_src.flush_for_snapshot(&mut thread);
        assert_eq!(gf_src.chunk_directory()[0].gen_floor, 2);
        let h_new = gf_src.alloc(&thread).unwrap();
        assert_eq!(h_new.generation, 3);
        gf_src.flush_for_snapshot(&mut thread);
        let gf_bytes = gf_src.dump_full().unwrap();
        let gf_layout = parse_base_layout(&gf_bytes).unwrap();
        let hdr_off = gf_layout.chunks[0].header_offset as usize;

        // (a) Corrupt slot 0 generation to `u32::MAX`:
        let mut max_gen_bytes = gf_bytes.clone();
        max_gen_bytes[hdr_off..hdr_off + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        resign_snapshot_digest(&mut max_gen_bytes);

        let calls_a = Arc::new(AtomicUsize::new(0));
        let hook_a = CountingTransformHook {
            calls: Arc::clone(&calls_a),
        };
        let mut dst_a: Table<Task> = Table::with_schema_version(Arc::clone(&domain), cfg, 2);
        let _ = dst_a.add_named_frozen_column::<u64>("col_a").unwrap();
        assert!(matches!(
            dst_a.restore_full_with_upgrade(&max_gen_bytes, &[], &hook_a),
            Err(PersistError::CorruptImage(_))
        ));
        assert_eq!(
            calls_a.load(Ordering::Relaxed),
            0,
            "transform_row MUST NOT run when Header contains u32::MAX"
        );

        // (b) Corrupt slot 1 (free slot with gen 2) to `0 < gen_floor (2)`:
        let mut low_gen_bytes = gf_bytes.clone();
        low_gen_bytes[hdr_off + 4..hdr_off + 8].copy_from_slice(&0u32.to_le_bytes());
        resign_snapshot_digest(&mut low_gen_bytes);

        let calls_b = Arc::new(AtomicUsize::new(0));
        let hook_b = CountingTransformHook {
            calls: Arc::clone(&calls_b),
        };
        let mut dst_b: Table<Task> = Table::with_schema_version(Arc::clone(&domain), cfg, 2);
        let _ = dst_b.add_named_frozen_column::<u64>("col_a").unwrap();
        assert!(matches!(
            dst_b.restore_full_with_upgrade(&low_gen_bytes, &[], &hook_b),
            Err(PersistError::CorruptImage(_))
        ));
        assert_eq!(
            calls_b.load(Ordering::Relaxed),
            0,
            "transform_row MUST NOT run when Header generation < gen_floor"
        );
    }

    // Ensure `SNAPSHOT_MAGIC` constant sanity check.
    assert_eq!(&full_bytes[..8], &SNAPSHOT_MAGIC);
}

#[test]
fn s2_hardening_1_private_staged_restore_no_premature_publish_and_zero_leak() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let cfg = TableConfig {
        chunk_shift: 4, // 16 slots/chunk -> 20 chunks crosses DIRECT_CHUNKS (16) into overflow radix!
        initial_generation: 0,
        magazine_shards: 2,
        release_empty_chunks: true,
    };

    // Build a 20-chunk source table (chunks 0..=19, 320 live rows) with Atomic + Guarded + Lock.
    let src: Table<Task> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    let src_lock = src
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let src_atom = src.add_named_atomic_column::<AtomicU64>("atom").unwrap();
    let src_val = src
        .add_named_guarded_column::<u64>("val", src_lock.domain())
        .unwrap();

    let mut handles = Vec::new();
    for i in 0..320u64 {
        let mut d = src.alloc_draft(&thread).unwrap();
        src_atom.init(&d, |a| a.store(0x1000 + i, Ordering::Relaxed));
        src_val.init(&mut d, 0x2000 + i);
        handles.push(d.publish());
    }
    src.flush_for_snapshot(&mut thread);
    let full_bytes = src.dump_full().unwrap();

    struct StageInspectHook<'a> {
        dst_atom: &'a rvisor_kernel_table::AtomicColumn<Task, AtomicU64>,
        domain: &'a Arc<QuiescenceDomain>,
        panic_on_overflow: bool,
        observed_calls: AtomicUsize,
    }

    impl TableSchemaUpgrade for StageInspectHook<'_> {
        fn plan(
            &self,
            _source: &TableSchemaDescriptor,
            target: &TableSchemaDescriptor,
        ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
            assert_eq!(target.columns.len(), 2);
            Ok(vec![
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 0 },
                ColumnUpgradePlan::TransformRow,
            ])
        }

        fn transform_row(
            &self,
            _target_col_idx: usize,
            _target_col: &ColumnDescriptor,
            source_row: &SourceRowView<'_>,
            dst: &mut [u8],
        ) -> Result<(), PersistError> {
            let call = self.observed_calls.fetch_add(1, Ordering::Relaxed);
            // Even while transforming rows in chunk 19 (overflow chunk!), ZERO
            // chunks (neither chunk 0 nor overflow chunk 16) may be published
            // into `dst_atom` yet!
            if call == 0 || source_row.row_index() >= 19 * 16 {
                let reader = self.domain.register();
                let pin = reader.pin();
                assert!(
                    self.dst_atom.get_pinned_by_index(&pin, 0).is_none(),
                    "chunk 0 MUST NOT be published before commit phase"
                );
                assert!(
                    self.dst_atom.get_pinned_by_index(&pin, 16 * 16).is_none(),
                    "overflow chunk 16 MUST NOT be published before commit phase"
                );
                assert_eq!(
                    self.dst_atom.allocated_bytes(),
                    0,
                    "column allocated_bytes must remain 0 until infallible commit"
                );
                assert!(self.dst_atom.chunk_region(0).is_none());
            }
            if self.panic_on_overflow && source_row.row_index() == 19 * 16 + 5 {
                panic!("simulated panic in chunk 19 during staged restore");
            }
            let prev = u64::from_le_bytes(source_row.column_bytes(1).unwrap().try_into().unwrap());
            dst.copy_from_slice(&(prev + 1).to_le_bytes());
            Ok(())
        }
    }

    let regions_before = MockPersistHost::thread_live_region_balance();
    {
        let mut dst: Table<Task> = Table::with_schema_version(Arc::clone(&domain), cfg, 2);
        let dst_lock = dst
            .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
            .unwrap();
        let dst_atom = dst.add_named_atomic_column::<AtomicU64>("atom").unwrap();
        let dst_val = dst
            .add_named_guarded_column::<u64>("val", dst_lock.domain())
            .unwrap();

        // 1. Panic mid-way through overflow chunk 19: ZERO chunks were ever
        //    published, ZERO regions leaked, table stays cleanly empty!
        let hook_panic = StageInspectHook {
            dst_atom: &dst_atom,
            domain: &domain,
            panic_on_overflow: true,
            observed_calls: AtomicUsize::new(0),
        };
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = dst.restore_full_with_upgrade(&full_bytes, &[], &hook_panic);
        }));
        assert!(panicked.is_err());
        assert_eq!(dst.stats().live_rows, 0);
        assert_eq!(dst.stats().header_bytes, 0);
        assert_eq!(dst.stats().column_bytes, 0);
        assert_eq!(dst_atom.allocated_bytes(), 0);
        assert_eq!(
            MockPersistHost::thread_live_region_balance(),
            regions_before,
            "panicking staged restore across 20 chunks must leak ZERO HostRegions"
        );

        // 2. Now run the same upgrade cleanly on `dst` via MappedBase:
        //    still zero premature visibility during transform_row, then ALL 20
        //    chunks + overflow radix commit atomically!
        let base_source_id = host.mock.register_source(full_bytes.clone());
        let base_layout = parse_base_layout_header_only(&full_bytes).unwrap();
        let hook_ok = StageInspectHook {
            dst_atom: &dst_atom,
            domain: &domain,
            panic_on_overflow: false,
            observed_calls: AtomicUsize::new(0),
        };
        dst.restore_mapped_base_with_upgrade(base_source_id, &base_layout, &[], &hook_ok)
            .unwrap();
        assert_eq!(hook_ok.observed_calls.load(Ordering::Relaxed), 320);
        assert_eq!(dst.stats().live_rows, 320);

        let pin = thread.pin();
        for (i, &h) in handles.iter().enumerate() {
            assert_eq!(
                dst_atom
                    .get_pinned_by_index(&pin, h.index)
                    .unwrap()
                    .load(Ordering::Acquire),
                0x1000 + i as u64
            );
            let g = dst_lock.read(&dst, h).unwrap();
            assert_eq!(*g.read(&dst_val), 0x2000 + i as u64 + 1);
        }
    }
    assert_eq!(
        MockPersistHost::thread_live_region_balance(),
        regions_before,
        "dropping restored 20-chunk table must release every staged chunk & radix region"
    );
}

#[test]
fn s2_hardening_2_dump_rejects_noslot_and_unregistered_owner_or_ownership() {
    let _host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let set = TableSet::new(Arc::clone(&domain));
    let cfg = TableConfig {
        chunk_shift: 4,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };

    // 1. Cross-table `GuardedColumn` whose guarding `LockColumn` has NO chunk 0 (`NoSlot`):
    //    MUST return `Err(PersistError::Busy(_))` instead of reading unlocked!
    {
        let empty_lock_tbl: Table<Task> = set.create_table(cfg);
        let absent_lock = empty_lock_tbl
            .add_named_lock_column("absent_lock", LockLevel::ThreadGroupSignal)
            .unwrap();

        let data_tbl: Table<WaitEntry> = set.create_table(cfg);
        let guarded = data_tbl
            .add_named_guarded_column::<u64>("guarded", absent_lock.domain())
            .unwrap();
        let mut d = data_tbl.alloc_draft(&thread).unwrap();
        guarded.init(&mut d, 42);
        let _h = d.publish();
        data_tbl.flush_for_snapshot(&mut thread);

        assert!(
            matches!(data_tbl.dump_full(), Err(PersistError::Busy(_))),
            "GuardedColumn with absent cross-table lock slot (NoSlot) must return Busy"
        );
        assert!(matches!(
            data_tbl.dirty_pages_for_snapshot(),
            Err(PersistError::Busy(_))
        ));
    }

    // 2. `DualGuardedColumn` with `NoSlot` on one or both cross-table locks:
    {
        let empty_a: Table<Task> = set.create_table(cfg);
        let lock_a = empty_a
            .add_named_lock_column("lock_a", LockLevel::ProcessTree)
            .unwrap();
        let empty_b: Table<WaitQueue> = set.create_table(cfg);
        let lock_b = empty_b
            .add_named_lock_column("lock_b", LockLevel::WaitQueue)
            .unwrap();

        let data_tbl: Table<WaitEntry> = set.create_table(cfg);
        let dual = data_tbl
            .add_named_dual_guarded_column::<u64>("dual", lock_a.domain(), lock_b.domain())
            .unwrap();
        let mut d = data_tbl.alloc_draft(&thread).unwrap();
        dual.init(&mut d, 77);
        let _h = d.publish();
        data_tbl.flush_for_snapshot(&mut thread);

        // Both lock_a and lock_b have NoSlot -> MUST return Busy!
        assert!(
            matches!(data_tbl.dump_full(), Err(PersistError::Busy(_))),
            "DualGuardedColumn with NoSlot on both locks must return Busy"
        );

        // Allocate row 0 on `empty_b` so `lock_b` has a real lock slot:
        // - unlocked `lock_b` -> acquires real shared read guard -> dump succeeds!
        // - write-locked `lock_b` (while `lock_a` is NoSlot) -> returns Busy!
        let hb = empty_b.alloc(&thread).unwrap();
        assert!(data_tbl.dump_full().is_ok());
        {
            let _wb = lock_b.write(&empty_b, hb).unwrap();
            assert!(matches!(data_tbl.dump_full(), Err(PersistError::Busy(_))));
        }
    }

    // 3. `PrivateColumn` with NO `OwnershipColumn` registered on the table:
    //    MUST return `Err(PersistError::NotQuiesced)` (never `ActiveDumpSync::NoLock`)!
    {
        let tbl: Table<Task> = set.create_table(cfg);
        let priv_col = tbl.add_named_private_column::<u64>("priv_only").unwrap();
        let mut d = tbl.alloc_draft(&thread).unwrap();
        priv_col.init(&mut d, 999);
        let _h = d.publish();
        tbl.flush_for_snapshot(&mut thread);

        assert_eq!(
            tbl.dump_full().unwrap_err(),
            PersistError::NotQuiesced,
            "PrivateColumn without registered OwnershipColumn must return NotQuiesced"
        );
        assert_eq!(
            tbl.dirty_pages_for_snapshot().unwrap_err(),
            PersistError::NotQuiesced
        );
    }

    // 4. `ContainerGuardedColumn` with NO `OwnerColumn` registered:
    //    MUST return `Err(PersistError::Busy(_))` (never `ActiveDumpSync::NoLock`)!
    {
        let q_tbl: Table<WaitQueue> = set.create_table(cfg);
        let q_lock = q_tbl
            .add_named_lock_column("q_lock", LockLevel::WaitQueue)
            .unwrap();
        let e_tbl: Table<WaitEntry> = set.create_table(cfg);
        let cg = e_tbl
            .add_named_container_guarded_column::<WaitQueue, u64>("cg_only", &q_lock)
            .unwrap();
        let mut d = e_tbl.alloc_draft(&thread).unwrap();
        cg.init(&mut d, 123);
        let _h = d.publish();
        e_tbl.flush_for_snapshot(&mut thread);

        assert!(
            matches!(e_tbl.dump_full(), Err(PersistError::Busy(_))),
            "ContainerGuardedColumn without registered OwnerColumn must return Busy"
        );
    }

    // 5. `ContainerGuardedColumn` whose recorded container's chunk was released (`NoSlot`):
    //    MUST return `Err(PersistError::Busy(_))` instead of reading unlocked!
    {
        let q_tbl: Table<WaitQueue> = set.create_table(cfg);
        let q_lock = q_tbl
            .add_named_lock_column("q_lock", LockLevel::WaitQueue)
            .unwrap();
        let q_head = q_tbl
            .add_named_guarded_column::<ListHead<WaitEntry>>("q_head", q_lock.domain())
            .unwrap();
        let qh = q_tbl.alloc(&thread).unwrap();

        let e_tbl: Table<WaitEntry> = set.create_table(cfg);
        let owner_col = e_tbl.add_named_owner_column("owner", &q_lock).unwrap();
        let cg_links = e_tbl
            .add_named_container_guarded_column::<WaitQueue, ListLinks<WaitEntry>>(
                "cg_links", &q_lock,
            )
            .unwrap();
        let eh = e_tbl.alloc(&thread).unwrap();
        {
            let mut qg = q_lock.write(&q_tbl, qh).unwrap();
            let mut head = *qg.read(&q_head);
            head.push_back_container(&mut qg, &owner_col, &e_tbl, &cg_links, eh);
            *qg.write(&q_head) = head;
        }
        // Release container `qh` and flush so `q_tbl`'s chunk 0 is detached (NoSlot).
        assert!(q_tbl.free(&thread, qh));
        q_tbl.flush_for_snapshot(&mut thread);
        e_tbl.flush_for_snapshot(&mut thread);

        assert!(
            matches!(e_tbl.dump_full(), Err(PersistError::Busy(_))),
            "ContainerGuardedColumn pointing to released container chunk (NoSlot) must return Busy"
        );
    }

    // 6. Dropped `GlobalLock` guarding a `GuardedColumn` -> returns `Busy` (no unlocked fallback).
    {
        let gl = GlobalLock::new(LockLevel::ProcessTree);
        let tbl: Table<Task> = set.create_table(cfg);
        let gc = tbl
            .add_named_guarded_column::<u64>("g", gl.domain())
            .unwrap();
        let mut d = tbl.alloc_draft(&thread).unwrap();
        gc.init(&mut d, 55);
        let _h = d.publish();
        tbl.flush_for_snapshot(&mut thread);
        drop(gl);

        assert!(matches!(tbl.dump_full(), Err(PersistError::Busy(_))));
    }
}

#[test]
fn s2_hardening_3_reject_spoofed_delta_free_state_on_untouched_mapped_base() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let cfg = TableConfig {
        chunk_shift: 4, // 16 slots/chunk
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };

    // Build a base table with 8 live slots (0..8) and 8 free slots (8..16).
    let src: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let src_lock = src
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let src_val = src
        .add_named_guarded_column::<u64>("val", src_lock.domain())
        .unwrap();
    for i in 0..8u64 {
        let mut d = src.alloc_draft(&thread).unwrap();
        src_val.init(&mut d, 1000 + i);
        let _ = d.publish();
    }
    src.flush_for_snapshot(&mut thread);
    let base_bytes = src.dump_full().unwrap();
    let base_layout = parse_base_layout_header_only(&base_bytes).unwrap();
    let base_source_id = host.mock.register_source(base_bytes.clone());

    // Attach base into a live clone and take a CLEAN delta (zero dirty header
    // pages in chunk 0 -> `hdr_touched == false`!).
    let mut clone_tbl: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let clone_lock = clone_tbl
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let _clone_val = clone_tbl
        .add_named_guarded_column::<u64>("val", clone_lock.domain())
        .unwrap();
    clone_tbl
        .restore_mapped_base(base_source_id, &base_layout, &[])
        .unwrap();
    let clean_delta = clone_tbl.dump_dirty_delta().unwrap();

    // Locate the chunk_directory[0] (14 bytes: state=1, flags=0, gen_floor=0, live=8, retired=0)
    // and chunk_free_state[0] (28 bytes: chunk_idx=0, live=8, retired=0, free=8, words=1, bitmap=0xFF00)
    // inside `clean_delta`!
    let mut expected_meta_tail = Vec::new();
    // chunk_directory: len=1, state=1, flags=0, gen_floor=0, live=8, retired=0
    expected_meta_tail.extend_from_slice(&1u32.to_le_bytes());
    expected_meta_tail.push(1u8); // Present
    expected_meta_tail.push(0u8); // dirty=false
    expected_meta_tail.extend_from_slice(&0u32.to_le_bytes()); // gen_floor=0
    expected_meta_tail.extend_from_slice(&8u32.to_le_bytes()); // live_count=8
    expected_meta_tail.extend_from_slice(&0u32.to_le_bytes()); // retired_count=0
    // chunk_free_state: count=1, chunk_idx=0, live=8, retired=0, free=8, words=1, bitmap=0xFF00
    expected_meta_tail.extend_from_slice(&1u32.to_le_bytes());
    expected_meta_tail.extend_from_slice(&0u32.to_le_bytes()); // chunk_idx=0
    expected_meta_tail.extend_from_slice(&8u32.to_le_bytes()); // live_count=8
    expected_meta_tail.extend_from_slice(&0u32.to_le_bytes()); // retired_count=0
    expected_meta_tail.extend_from_slice(&8u32.to_le_bytes()); // free_count=8
    expected_meta_tail.extend_from_slice(&1u32.to_le_bytes()); // word_count=1
    expected_meta_tail.extend_from_slice(&0xFF00u64.to_le_bytes()); // free_bitmap[0]

    let pos = clean_delta
        .windows(expected_meta_tail.len())
        .position(|w| w == expected_meta_tail.as_slice())
        .expect("locate chunk_directory + chunk_free_state in clean delta");

    // 1. Craft a delta with `hdr_touched == false` and a FORGED `chunk_free_state`
    //    that marks live base slot 0 as FREE (live=7, free=9, bitmap=0xFF01)!
    let mut spoofed_free_delta = clean_delta.clone();
    // Patch chunk_directory[0].live_count (pos + 4 + 6) = 7
    spoofed_free_delta[pos + 10..pos + 14].copy_from_slice(&7u32.to_le_bytes());
    // Patch chunk_free_state[0].live_count (pos + 18 + 8) = 7
    spoofed_free_delta[pos + 26..pos + 30].copy_from_slice(&7u32.to_le_bytes());
    // Patch chunk_free_state[0].free_count (pos + 18 + 16) = 9
    spoofed_free_delta[pos + 34..pos + 38].copy_from_slice(&9u32.to_le_bytes());
    // Patch chunk_free_state[0].free_bitmap[0] (pos + 18 + 24) = 0xFF01 (slot 0 spoofed free!)
    spoofed_free_delta[pos + 42..pos + 50].copy_from_slice(&0xFF01u64.to_le_bytes());
    resign_snapshot_digest(&mut spoofed_free_delta);

    let mut dst_a: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let dst_a_lock = dst_a
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let _ = dst_a
        .add_named_guarded_column::<u64>("val", dst_a_lock.domain())
        .unwrap();
    assert!(
        matches!(
            dst_a.restore_mapped_base(
                base_source_id,
                &base_layout,
                &[spoofed_free_delta.as_slice()],
            ),
            Err(PersistError::CorruptImage(_))
        ),
        "untouched MappedBase chunk with spoofed delta chunk_free_state MUST be rejected!"
    );
    assert_eq!(dst_a.stats().header_bytes, 0);
    assert_eq!(dst_a.stats().column_bytes, 0);

    // 2. Craft a delta with `hdr_touched == false` and a FORGED `gen_floor` (0 -> 2):
    let mut spoofed_floor_delta = clean_delta.clone();
    // Patch chunk_directory[0].gen_floor (pos + 4 + 2) = 2
    spoofed_floor_delta[pos + 6..pos + 10].copy_from_slice(&2u32.to_le_bytes());
    resign_snapshot_digest(&mut spoofed_floor_delta);

    let mut dst_b: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let dst_b_lock = dst_b
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let _ = dst_b
        .add_named_guarded_column::<u64>("val", dst_b_lock.domain())
        .unwrap();
    assert!(
        matches!(
            dst_b.restore_mapped_base(
                base_source_id,
                &base_layout,
                &[spoofed_floor_delta.as_slice()],
            ),
            Err(PersistError::CorruptImage(_))
        ),
        "untouched MappedBase chunk with spoofed delta gen_floor MUST be rejected!"
    );

    // 3. Defense-in-depth against mutated `pub` `TableBaseLayout.info.chunk_free_state`:
    {
        let mut mutated_layout = base_layout.clone();
        mutated_layout.info.chunk_free_state[0].free_bitmap[0] |= 1u64 << 20; // out-of-range bit
        let mut dst_c: Table<Task> = Table::new(Arc::clone(&domain), cfg);
        let dst_c_lock = dst_c
            .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
            .unwrap();
        let _ = dst_c
            .add_named_guarded_column::<u64>("val", dst_c_lock.domain())
            .unwrap();
        assert!(matches!(
            dst_c.restore_mapped_base(base_source_id, &mutated_layout, &[]),
            Err(PersistError::CorruptImage(_))
        ));
    }

    // 4. `decode_chunk_directory` rejects `retired_count > chunk_len`:
    {
        let base_pos = base_bytes
            .windows(expected_meta_tail.len())
            .position(|w| w == expected_meta_tail.as_slice())
            .expect("locate chunk_directory in base image");
        let mut bad_retired = base_bytes.clone();
        bad_retired[base_pos + 14..base_pos + 18].copy_from_slice(&999u32.to_le_bytes());
        resign_snapshot_digest(&mut bad_retired);
        assert!(matches!(
            parse_base_layout(&bad_retired),
            Err(PersistError::CorruptImage(_))
        ));
    }

    // 5. `parse_base_layout_header_only` rejects `header_offset.checked_add(header_len)` overflow:
    {
        let meta_len = base_layout.info.metadata_len as usize;
        // Placement record for 1 chunk, 1 col:
        // chunk_idx(4) + header_offset(8) + header_len(4) + col_off(8) + col_len(4) = 28 bytes
        let hdr_off_pos = meta_len - 24;
        assert_eq!(
            u64::from_le_bytes(base_bytes[hdr_off_pos..hdr_off_pos + 8].try_into().unwrap()),
            base_layout.chunks[0].header_offset
        );
        let mut overflow_hdr = base_bytes.clone();
        let overflowing_off = !(4096u64 - 1); // 0xFFFF_FFFF_FFFF_F000; + 4096 overflows!
        overflow_hdr[hdr_off_pos..hdr_off_pos + 8].copy_from_slice(&overflowing_off.to_le_bytes());
        assert!(matches!(
            parse_base_layout_header_only(&overflow_hdr[..meta_len]),
            Err(PersistError::CorruptImage(_))
        ));
    }
}
