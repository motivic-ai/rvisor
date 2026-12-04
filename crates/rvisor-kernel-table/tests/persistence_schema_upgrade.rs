//! Package S2 persistence tests: schema mismatch rejection, upgrade hooks, overflow chunks, and rollback.

mod persistence_common;

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use persistence_common::{FrozenLabel48, MetaV1, MetaV2, make_label, router_host};
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::{Dentry, Task};
use rvisor_kernel_table::{
    AdditiveZeroUpgrade, ChunkState, ColumnDescriptor, ColumnSpec, ColumnUpgradePlan, PersistError,
    Plain, QuiescenceDomain, SourceRowView, Table, TableConfig, TableSchemaDescriptor,
    TableSchemaUpgrade, define_atomic_row, inspect_snapshot, parse_base_layout,
};
use std::sync::Arc;

// ===========================================================================
// TEST 5: Schema Mismatch Rejection + Schema Upgrade Hooks (Add Col & Widen Col)
// ===========================================================================

struct WidenMetaV1ToV2Upgrade;

impl TableSchemaUpgrade for WidenMetaV1ToV2Upgrade {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        if source.schema_version != 1 || target.schema_version != 2 {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: "only v1 -> v2 supported".to_owned(),
            });
        }
        let mut plans = Vec::with_capacity(target.columns.len());
        for col in &target.columns {
            match col.name.as_str() {
                "meta" => plans.push(ColumnUpgradePlan::TransformRow),
                "new_flags" => plans.push(ColumnUpgradePlan::ZeroDefault),
                "computed_tag" => plans.push(ColumnUpgradePlan::TransformRow),
                other => {
                    let src_idx = source.column_index_by_name(other).ok_or_else(|| {
                        PersistError::UnsupportedSchemaUpgrade {
                            from_version: source.schema_version,
                            to_version: target.schema_version,
                            reason: format!("missing source column `{other}`"),
                        }
                    })?;
                    plans.push(ColumnUpgradePlan::DirectFromSource {
                        source_col_idx: src_idx,
                    });
                }
            }
        }
        Ok(plans)
    }

    fn transform_row(
        &self,
        _target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &SourceRowView<'_>,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        let old_meta_bytes = source_row
            .column_bytes_by_name("meta")
            .ok_or(PersistError::CorruptImage("missing v1 meta column"))?;
        let old = MetaV1::read_plain(old_meta_bytes);
        match target_col.name.as_str() {
            "meta" => {
                let upgraded = MetaV2 {
                    ino: old.ino,
                    mode: old.mode,
                    nlink: old.nlink,
                    generation_tag: (source_row.generation() as u64) << 32
                        | (source_row.row_index() as u64),
                };
                upgraded.write_plain(dst);
            }
            "computed_tag" => {
                let tag: u64 = old.ino.wrapping_mul(3) ^ (old.mode as u64);
                tag.write_plain(dst);
            }
            _ => {}
        }
        Ok(())
    }
}

#[test]
fn s2_schema_mismatch_rejection_and_schema_upgrade_hooks() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let cfg = TableConfig {
        chunk_shift: 6, // 64 slots/chunk
        initial_generation: 0,
        magazine_shards: 2,
        release_empty_chunks: true,
    };

    // Build a v1 table with columns `["meta" (MetaV1 16B), "name" (FrozenLabel48)]`.
    let v1: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    let v1_lock = v1
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let v1_meta = v1
        .add_named_guarded_column::<MetaV1>("meta", v1_lock.domain())
        .unwrap();
    let v1_name = v1.add_named_frozen_column::<FrozenLabel48>("name").unwrap();

    let mut handles = Vec::new();
    for i in 0..80u64 {
        let mut d = v1.alloc_draft(&thread).unwrap();
        v1_meta.init(
            &mut d,
            MetaV1 {
                ino: 500 + i,
                mode: 0o100644,
                nlink: (i as u32) + 1,
            },
        );
        v1_name.init(&mut d, make_label(&format!("file-{i}"), i * 13 + 7));
        handles.push(d.publish());
    }
    v1.flush_for_snapshot(&mut thread);
    let v1_bytes = v1.dump_full().unwrap();
    let v1_layout = parse_base_layout(&v1_bytes).unwrap();
    let v1_src = host.mock.register_source(v1_bytes.clone());

    // --- 1. Rejections ---
    // (a) Checksum corruption rejected!
    let mut corrupted = v1_bytes.clone();
    let last = corrupted.len() - 1;
    corrupted[last] ^= 0x01;
    assert!(matches!(
        inspect_snapshot(&corrupted),
        Err(PersistError::ChecksumMismatch { .. })
    ));

    // (b) Wrong ObjectKind rejected!
    let mut wrong_kind: Table<Task> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    assert!(matches!(
        wrong_kind.restore_full(&v1_bytes),
        Err(PersistError::KindMismatch { .. })
    ));

    // (c) Wrong chunk_shift rejected!
    let mut wrong_shift: Table<Dentry> = Table::with_schema_version(
        Arc::clone(&domain),
        TableConfig {
            chunk_shift: 5,
            ..cfg
        },
        1,
    );
    assert!(matches!(
        wrong_shift.restore_full(&v1_bytes),
        Err(PersistError::ChunkShiftMismatch { .. })
    ));

    // (d) Wrong schema_version rejected without upgrade hook!
    let mut wrong_ver: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 2);
    let wv_lock = wrong_ver
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let _ = wrong_ver
        .add_named_guarded_column::<MetaV1>("meta", wv_lock.domain())
        .unwrap();
    let _ = wrong_ver
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    assert!(matches!(
        wrong_ver.restore_full(&v1_bytes),
        Err(PersistError::SchemaVersionMismatch {
            expected: 2,
            found: 1
        })
    ));

    // (e) Extra column / column mismatch rejected without upgrade hook!
    let mut wrong_col: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    let wc_lock = wrong_col
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let _ = wrong_col
        .add_named_guarded_column::<MetaV2>("meta", wc_lock.domain())
        .unwrap();
    let _ = wrong_col
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    assert!(matches!(
        wrong_col.restore_full(&v1_bytes),
        Err(PersistError::ColumnSchemaMismatch { .. })
    ));

    // (f) Non-empty target table rejected!
    let mut non_empty: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    let _ = non_empty.alloc(&thread).unwrap();
    assert_eq!(
        non_empty.restore_full(&v1_bytes),
        Err(PersistError::TargetTableNotEmpty)
    );

    // --- 2. Built-in `AdditiveZeroUpgrade` (v1 -> v2 adding new zero-default column) ---
    for mapped in [true, false] {
        let mut v2_add: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 2);
        let l = v2_add
            .add_named_lock_column("lock", LockLevel::DentryRow)
            .unwrap();
        let meta = v2_add
            .add_named_guarded_column::<MetaV1>("meta", l.domain())
            .unwrap();
        let name = v2_add
            .add_named_frozen_column::<FrozenLabel48>("name")
            .unwrap();
        let extra = v2_add
            .add_named_atomic_column::<AtomicU64>("extra_flags")
            .unwrap();

        let map_before = host.mock.map_private_calls_for_source(v1_src);
        if mapped {
            v2_add
                .restore_mapped_base_with_upgrade(
                    v1_src,
                    &v1_layout,
                    &[],
                    &AdditiveZeroUpgrade::new(),
                )
                .unwrap();
            // 2 chunks * (Header + meta + name) = 6 `map_readonly_private` calls!
            // `extra_flags` is allocated fresh anonymous zeroed!
            assert_eq!(
                host.mock.map_private_calls_for_source(v1_src) - map_before,
                6
            );
            assert!(meta.dirty_pages_for_snapshot().unwrap().is_empty());
            assert!(name.dirty_pages_for_snapshot().unwrap().is_empty());
        } else {
            v2_add
                .restore_full_with_upgrade(&v1_bytes, &[], &AdditiveZeroUpgrade::new())
                .unwrap();
        }

        let pin = thread.pin();
        for (i, &h) in handles.iter().enumerate() {
            assert_eq!(l.read(&v2_add, h).unwrap().read(&meta).ino, 500 + i as u64);
            assert_eq!(
                name.get(&pin, &v2_add, h).unwrap().hash,
                (i as u64) * 13 + 7
            );
            assert_eq!(
                extra.get(&pin, &v2_add, h).unwrap().load(Ordering::Relaxed),
                0,
                "newly added column must be zero-defaulted"
            );
        }
    }

    // --- 3. Custom `WidenMetaV1ToV2Upgrade` (widening `meta` 16B->24B, adding
    //     zero-default `new_flags`, adding computed `computed_tag`, while keeping
    //     unchanged `name` zero-copy `MAP_PRIVATE`!) ---
    for mapped in [true, false] {
        let mut v2: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 2);
        let l = v2
            .add_named_lock_column("lock", LockLevel::DentryRow)
            .unwrap();
        let meta2 = v2
            .add_named_guarded_column::<MetaV2>(ColumnSpec::new("meta").with_version(2), l.domain())
            .unwrap();
        let name2 = v2.add_named_frozen_column::<FrozenLabel48>("name").unwrap();
        let new_flags = v2
            .add_named_atomic_column::<AtomicU32>("new_flags")
            .unwrap();
        let computed = v2.add_named_frozen_column::<u64>("computed_tag").unwrap();

        if mapped {
            v2.restore_mapped_base_with_upgrade(v1_src, &v1_layout, &[], &WidenMetaV1ToV2Upgrade)
                .unwrap();
            // Unchanged `name2` column + `Header` stayed ZERO-COPY clean `MAP_PRIVATE`!
            assert!(v2.header_dirty_pages_for_snapshot().unwrap().is_empty());
            assert!(name2.dirty_pages_for_snapshot().unwrap().is_empty());
        } else {
            v2.restore_full_with_upgrade(&v1_bytes, &[], &WidenMetaV1ToV2Upgrade)
                .unwrap();
        }

        let pin = thread.pin();
        for (i, &h) in handles.iter().enumerate() {
            let m = *l.read(&v2, h).unwrap().read(&meta2);
            assert_eq!(m.ino, 500 + i as u64);
            assert_eq!(m.mode, 0o100644);
            assert_eq!(m.nlink, (i as u32) + 1);
            assert_eq!(
                m.generation_tag,
                ((h.generation as u64) << 32) | (h.index as u64)
            );
            assert_eq!(name2.get(&pin, &v2, h).unwrap().hash, (i as u64) * 13 + 7);
            assert_eq!(
                new_flags.get(&pin, &v2, h).unwrap().load(Ordering::Relaxed),
                0
            );
            assert_eq!(
                *computed.get(&pin, &v2, h).unwrap(),
                (500 + i as u64).wrapping_mul(3) ^ 0o100644
            );
        }
    }

    // --- 4. Canary rollback (`allow_drop_unknown_columns = true`): load v2 snapshot
    //     back into a v1 table that doesn't know about the added column! ---
    let mut v2_canary: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 2);
    let vc_lock = v2_canary
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let _ = v2_canary
        .add_named_guarded_column::<MetaV1>("meta", vc_lock.domain())
        .unwrap();
    let _ = v2_canary
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    let _ = v2_canary
        .add_named_atomic_column::<AtomicU64>("canary_only_col")
        .unwrap();
    v2_canary
        .restore_full_with_upgrade(&v1_bytes, &[], &AdditiveZeroUpgrade::new())
        .unwrap();
    let v2_canary_bytes = v2_canary.dump_full().unwrap();

    let mut v1_rollback: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    let rb_lock = v1_rollback
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let rb_meta = v1_rollback
        .add_named_guarded_column::<MetaV1>("meta", rb_lock.domain())
        .unwrap();
    let rb_name = v1_rollback
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    v1_rollback
        .restore_full_with_upgrade(
            &v2_canary_bytes,
            &[],
            &AdditiveZeroUpgrade::new().with_drop_unknown_columns(true),
        )
        .unwrap();
    assert_eq!(
        rb_lock
            .read(&v1_rollback, handles[7])
            .unwrap()
            .read(&rb_meta)
            .ino,
        507
    );
    assert_eq!(
        rb_name
            .get(&thread.pin(), &v1_rollback, handles[7])
            .unwrap()
            .hash,
        7 * 13 + 7
    );
}

// ===========================================================================
// TEST 7: Overflow Radix Chunks (> DIRECT_CHUNKS), Empty Tables, Upgrade+Deltas,
//         Non-Direct-Mappable Layout, and Clean Rollback on Failed Restore
// ===========================================================================

define_atomic_row! {
    /// Intentionally contains 4 bytes of internal alignment padding (`size_of == 16`,
    /// `PLAIN_SIZE == 12`) so `DIRECT_MAP_COMPATIBLE == false`.
    #[derive(Debug)]
    struct PaddedGapAtomic {
        tag: AtomicU32,
        big: AtomicU64,
    }
}

#[test]
fn s2_overflow_chunks_empty_table_upgrade_with_deltas_and_rollback() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    // 1. Empty table full dump/restore + delta adding chunk 0 (`ReplaceZeroed`)!
    let small_cfg = TableConfig {
        chunk_shift: 2, // 4 slots/chunk -> 25 chunks exercises 2-level radix overflow!
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let empty_t: Table<Dentry> = Table::new(Arc::clone(&domain), small_cfg);
    let _ = empty_t.add_named_frozen_column::<u64>("v").unwrap();
    let empty_full = empty_t.dump_full().unwrap();
    let empty_layout = parse_base_layout(&empty_full).unwrap();
    let empty_src = host.mock.register_source(empty_full.clone());

    let mut empty_restored: Table<Dentry> = Table::new(Arc::clone(&domain), small_cfg);
    let er_v = empty_restored.add_named_frozen_column::<u64>("v").unwrap();
    empty_restored
        .restore_mapped_base(empty_src, &empty_layout, &[])
        .unwrap();
    assert_eq!(empty_restored.stats().live_rows, 0);
    assert_eq!(empty_restored.stats().present_chunks, 0);

    // Allocate 100 rows (= 25 chunks -> chunks 16..25 sit in 2-level radix overflow!)
    let mut ov_handles = Vec::new();
    for i in 0..100u64 {
        let mut d = empty_restored.alloc_draft(&thread).unwrap();
        er_v.init(&mut d, i * 17 + 1);
        ov_handles.push(d.publish());
    }
    // Free chunk 18 (slots 72..76 -> Absent in overflow radix!) and chunk 2 (slots 8..12)
    for &h in &ov_handles[72..76] {
        assert!(empty_restored.free(&thread, h));
    }
    for &h in &ov_handles[8..12] {
        assert!(empty_restored.free(&thread, h));
    }
    empty_restored.flush_for_snapshot(&mut thread);

    // Test delta on top of empty base creating all 23 present chunks across direct + overflow!
    let ov_delta = empty_restored.dump_dirty_delta().unwrap();
    let mut ov_from_delta: Table<Dentry> = Table::new(Arc::clone(&domain), small_cfg);
    let ov_v = ov_from_delta.add_named_frozen_column::<u64>("v").unwrap();
    ov_from_delta
        .restore_mapped_base(empty_src, &empty_layout, &[&ov_delta])
        .unwrap();
    assert_eq!(ov_from_delta.stats().present_chunks, 23);
    assert_eq!(
        ov_from_delta.chunk_directory()[18].state,
        ChunkState::Absent
    );
    assert_eq!(ov_from_delta.chunk_directory()[18].gen_floor, 2);
    {
        let pin = thread.pin();
        for (i, &h) in ov_handles.iter().enumerate() {
            if (8..12).contains(&i) || (72..76).contains(&i) {
                assert!(!ov_from_delta.is_live(h));
            } else {
                assert_eq!(
                    *ov_v.get(&pin, &ov_from_delta, h).unwrap(),
                    i as u64 * 17 + 1
                );
            }
        }
    }

    // Full dump + mapped restore of the 25-chunk overflow table!
    let ov_full = ov_from_delta.dump_full().unwrap();
    let ov_layout = parse_base_layout(&ov_full).unwrap();
    let ov_src = host.mock.register_source(ov_full);
    let mut ov_mapped: Table<Dentry> = Table::new(Arc::clone(&domain), small_cfg);
    let ovm_v = ov_mapped.add_named_frozen_column::<u64>("v").unwrap();
    ov_mapped
        .restore_mapped_base(ov_src, &ov_layout, &[])
        .unwrap();
    assert_eq!(
        ov_mapped
            .dirty_pages_for_snapshot()
            .unwrap()
            .total_dirty_pages(),
        0
    );
    assert_eq!(
        *ovm_v
            .get(&thread.pin(), &ov_mapped, ov_handles[99])
            .unwrap(),
        99 * 17 + 1
    );

    // 2. Schema upgrade (`WidenMetaV1ToV2Upgrade`) WITH a v1 delta modifying a
    //    base chunk AND adding a brand-new `ReplaceZeroed` chunk!
    let up_cfg = TableConfig {
        chunk_shift: 4, // 16 slots/chunk
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let u_v1: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), up_cfg, 1);
    let u_l1 = u_v1
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let u_m1 = u_v1
        .add_named_guarded_column::<MetaV1>("meta", u_l1.domain())
        .unwrap();
    let u_n1 = u_v1
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    let mut u_handles = Vec::new();
    for i in 0..16u64 {
        let mut d = u_v1.alloc_draft(&thread).unwrap();
        u_m1.init(
            &mut d,
            MetaV1 {
                ino: 10 + i,
                mode: 0o600,
                nlink: 1,
            },
        );
        u_n1.init(&mut d, make_label(&format!("u-{i}"), i + 1));
        u_handles.push(d.publish());
    }
    u_v1.flush_for_snapshot(&mut thread);
    let u_base_bytes = u_v1.dump_full().unwrap();
    let u_base_layout = parse_base_layout(&u_base_bytes).unwrap();
    let u_base_src = host.mock.register_source(u_base_bytes.clone());

    let mut u_v1_clone: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), up_cfg, 1);
    let uc_l = u_v1_clone
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let uc_m = u_v1_clone
        .add_named_guarded_column::<MetaV1>("meta", uc_l.domain())
        .unwrap();
    let uc_n = u_v1_clone
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    u_v1_clone
        .restore_mapped_base(u_base_src, &u_base_layout, &[])
        .unwrap();
    // Mutate row 3 in chunk 0 AND allocate row 16 in new chunk 1!
    {
        let mut wg = uc_l.write(&u_v1_clone, u_handles[3]).unwrap();
        wg.write(&uc_m).ino = 9999;
    }
    let mut d16 = u_v1_clone.alloc_draft(&thread).unwrap();
    uc_m.init(
        &mut d16,
        MetaV1 {
            ino: 7777,
            mode: 0o777,
            nlink: 4,
        },
    );
    uc_n.init(&mut d16, make_label("chunk1-row", 4242));
    let h16 = d16.publish();
    u_v1_clone.flush_for_snapshot(&mut thread);
    let u_delta1 = u_v1_clone.dump_dirty_delta().unwrap();

    // Upgrade (v1_base + v1_delta1) directly into v2 via `restore_mapped_base_with_upgrade`!
    let mut u_v2: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), up_cfg, 2);
    let u2_l = u_v2
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let u2_m = u_v2
        .add_named_guarded_column::<MetaV2>(ColumnSpec::new("meta").with_version(2), u2_l.domain())
        .unwrap();
    let u2_n = u_v2
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    let u2_f = u_v2
        .add_named_atomic_column::<AtomicU32>("new_flags")
        .unwrap();
    let u2_c = u_v2.add_named_frozen_column::<u64>("computed_tag").unwrap();
    u_v2.restore_mapped_base_with_upgrade(
        u_base_src,
        &u_base_layout,
        &[&u_delta1],
        &WidenMetaV1ToV2Upgrade,
    )
    .unwrap();

    assert_eq!(
        u2_l.read(&u_v2, u_handles[3]).unwrap().read(&u2_m).ino,
        9999
    );
    assert_eq!(
        *u2_c.get(&thread.pin(), &u_v2, u_handles[3]).unwrap(),
        9999u64.wrapping_mul(3) ^ 0o600
    );
    assert_eq!(u2_l.read(&u_v2, h16).unwrap().read(&u2_m).ino, 7777);
    assert_eq!(u2_n.get(&thread.pin(), &u_v2, h16).unwrap().hash, 4242);
    assert_eq!(
        u2_f.get(&thread.pin(), &u_v2, h16)
            .unwrap()
            .load(Ordering::Relaxed),
        0
    );

    // 3. Non-direct-mappable `PaddedGapAtomic` (internal padding -> DIRECT_MAP_COMPATIBLE == false):
    //    - `restore_full` works 100%!
    //    - `restore_mapped_base` cleanly returns `ColumnNotDirectMappable` AND rolls back cleanly!
    let gap_src_tbl: Table<Task> = Table::new(Arc::clone(&domain), up_cfg);
    let gap_col = gap_src_tbl
        .add_named_atomic_column::<PaddedGapAtomic>("gap")
        .unwrap();
    assert!(!gap_col.descriptor().direct_map_compatible);
    assert_eq!(gap_col.descriptor().elem_size, 12);
    assert_eq!(gap_col.descriptor().elem_stride, 16);
    let gd = gap_src_tbl.alloc_draft(&thread).unwrap();
    gap_col.init(&gd, |g| {
        g.tag.store(0x1234_5678, Ordering::Relaxed);
        g.big.store(0xFEDC_BA98_7654_3210, Ordering::Relaxed);
    });
    let gh = gd.publish();
    gap_src_tbl.flush_for_snapshot(&mut thread);

    let gap_bytes = gap_src_tbl.dump_full().unwrap();
    let gap_layout = parse_base_layout(&gap_bytes).unwrap();
    let gap_src_id = host.mock.register_source(gap_bytes.clone());

    let mut gap_dst_tbl: Table<Task> = Table::new(Arc::clone(&domain), up_cfg);
    let gap_dst_col = gap_dst_tbl
        .add_named_atomic_column::<PaddedGapAtomic>("gap")
        .unwrap();
    // `restore_mapped_base` must reject non-direct-mappable column AND roll back cleanly!
    let err = gap_dst_tbl
        .restore_mapped_base(gap_src_id, &gap_layout, &[])
        .unwrap_err();
    assert_eq!(
        err,
        PersistError::ColumnNotDirectMappable {
            column_name: "gap".to_owned()
        }
    );
    assert_eq!(gap_dst_tbl.stats().present_chunks, 0);
    assert_eq!(gap_dst_tbl.stats().header_bytes, 0);
    assert_eq!(gap_dst_tbl.stats().column_bytes, 0);

    // After clean rollback, `restore_full` on the SAME table succeeds cleanly!
    gap_dst_tbl.restore_full(&gap_bytes).unwrap();
    let pin = thread.pin();
    let got = gap_dst_col.get(&pin, &gap_dst_tbl, gh).unwrap();
    assert_eq!(got.tag.load(Ordering::Relaxed), 0x1234_5678);
    assert_eq!(got.big.load(Ordering::Relaxed), 0xFEDC_BA98_7654_3210);
}
