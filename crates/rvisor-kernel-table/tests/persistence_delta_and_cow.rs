//! Package S2 persistence tests: mapped-base CoW clones, delta chains, ABA/recycling, and lineage.

mod persistence_common;

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use persistence_common::{FrozenLabel48, RowMeta24, make_label, router_host};
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::{Dentry, Task};
use rvisor_kernel_table::{
    ChunkState, Handle, PersistError, Plain, QuiescenceDomain, SnapshotImageKind, Table,
    TableConfig, inspect_snapshot, parse_base_layout, parse_base_layout_header_only,
};
use std::sync::Arc;

// ===========================================================================
// TEST 2: Read-Mostly `map_readonly_private` Clone + Single-Page Dirty Delta
// ===========================================================================

#[test]
fn s2_mapped_base_clone_zero_dirty_single_page_delta_and_zeroing_mutation() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    // 256 slots/chunk * 24 bytes/row = 6144 bytes -> 2 exact 4 KiB pages per chunk
    // with slot 170 straddling the 4096-byte page boundary!
    let cfg = TableConfig {
        chunk_shift: 8, // 256 slots/chunk
        initial_generation: 0,
        magazine_shards: 2,
        release_empty_chunks: true,
    };

    let base_table: Table<Dentry> = Table::new(Arc::clone(&domain), cfg);
    let base_lock = base_table
        .add_named_lock_column("row_lock", LockLevel::DentryRow)
        .unwrap();
    let base_meta = base_table
        .add_named_guarded_column::<RowMeta24>("meta", base_lock.domain())
        .unwrap();
    let base_pin = base_table
        .add_named_atomic_column::<AtomicU32>("pin")
        .unwrap();
    let base_name = base_table
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();

    // Populate 3 full chunks = 768 rows (chunks 0, 1, 2).
    let mut handles = Vec::with_capacity(768);
    for i in 0..768u64 {
        let mut d = base_table.alloc_draft(&thread).unwrap();
        base_meta.init(
            &mut d,
            RowMeta24 {
                id: i + 10_000,
                flags: 0xAA55_0000 | (i as u32),
                mode: 0o755,
                parent: Handle::from_raw_parts((i % 256) as u32, 1),
            },
        );
        base_pin.init(&d, |p| p.store((i as u32) + 1, Ordering::Relaxed));
        base_name.init(&mut d, make_label(&format!("dentry-{i:04}"), i * 31 + 5));
        handles.push(d.publish());
    }
    base_table.flush_for_snapshot(&mut thread);

    let base_bytes = base_table.dump_full().unwrap();
    let base_layout = parse_base_layout(&base_bytes).unwrap();
    // Also verify header-only parsing matches full layout!
    let header_only_layout =
        parse_base_layout_header_only(&base_bytes[..base_layout.info.metadata_len as usize])
            .unwrap();
    assert_eq!(header_only_layout, base_layout);

    let source_id = host.mock.register_source(base_bytes.clone());

    // Restore clone via `restore_mapped_base`!
    let map_calls_before = host.mock.map_private_calls_for_source(source_id);
    let mut clone1: Table<Dentry> = Table::new(Arc::clone(&domain), cfg);
    let c1_lock = clone1
        .add_named_lock_column("row_lock", LockLevel::DentryRow)
        .unwrap();
    let c1_meta = clone1
        .add_named_guarded_column::<RowMeta24>("meta", c1_lock.domain())
        .unwrap();
    let c1_pin = clone1.add_named_atomic_column::<AtomicU32>("pin").unwrap();
    let c1_name = clone1
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();

    clone1
        .restore_mapped_base(source_id, &base_layout, &[])
        .unwrap();

    // 3 chunks * (1 Header + 3 persisted columns) = 12 `map_readonly_private` calls!
    // Lock column MUST NOT be mapped via `map_readonly_private`!
    assert_eq!(
        host.mock.map_private_calls_for_source(source_id) - map_calls_before,
        12
    );

    // Read every row across all chunks (read-only workload) -> MUST report 0 dirty pages!
    {
        let pin = thread.pin();
        for (i, &h) in handles.iter().enumerate() {
            assert_eq!(
                c1_pin
                    .get(&pin, &clone1, h)
                    .unwrap()
                    .load(Ordering::Relaxed),
                (i as u32) + 1
            );
            assert_eq!(
                c1_name.get(&pin, &clone1, h).unwrap().hash,
                (i as u64) * 31 + 5
            );
            let rg = c1_lock.read(&clone1, h).unwrap();
            assert_eq!(rg.read(&c1_meta).id, (i as u64) + 10_000);
        }
    }

    let c1_hdr0 = clone1.header_chunk_region(0).unwrap().id;
    let dirty_queries_before = host.mock.dirty_queries_for_region(c1_hdr0);
    let dirty_clean = clone1.dirty_pages_for_snapshot().unwrap();
    assert!(
        host.mock.dirty_queries_for_region(c1_hdr0) > dirty_queries_before,
        "dirty_pages_for_snapshot must route through Host::dirty_pages"
    );
    assert_eq!(
        dirty_clean.total_dirty_pages(),
        0,
        "read-only workload on mapped base MUST dirty 0 pages"
    );
    assert!(clone1.header_dirty_pages_for_snapshot().unwrap().is_empty());
    assert!(c1_meta.dirty_pages_for_snapshot().unwrap().is_empty());
    assert!(c1_pin.dirty_pages_for_snapshot().unwrap().is_empty());
    assert!(c1_name.dirty_pages_for_snapshot().unwrap().is_empty());

    // Now mutate EXACTLY 1 row:
    // - Row 260 (chunk 1, slot 4 -> page 0 of `meta`) -> change to a new value.
    // - Row 170 (chunk 0, slot 170 -> straddles 4080..4104 across page 0 & 1 of `meta`!)
    //   -> mutate its `id` (bytes 4080..4088, strictly inside page 0!) to 0, leaving
    //   page 1 UNTOUCHED!
    {
        let mut wg = c1_lock.write(&clone1, handles[260]).unwrap();
        *wg.write(&c1_meta) = RowMeta24::zeroed(); // explicit mutation to ALL ZEROS!
    }
    {
        let mut wg = c1_lock.write(&clone1, handles[170]).unwrap();
        wg.write(&c1_meta).id = 0x1122_3344_5566_7788;
    }

    let dirty_after = clone1.dirty_pages_for_snapshot().unwrap();
    assert!(
        dirty_after.header_dirty_pages.is_empty(),
        "mutating guarded column must dirty 0 Header pages"
    );
    assert!(c1_pin.dirty_pages_for_snapshot().unwrap().is_empty());
    assert!(c1_name.dirty_pages_for_snapshot().unwrap().is_empty());
    let meta_dirty = c1_meta.dirty_pages_for_snapshot().unwrap();
    assert_eq!(
        meta_dirty.len(),
        2,
        "only page 0 of chunk 0 and page 0 of chunk 1 should be dirty"
    );
    assert_eq!(meta_dirty[0].chunk_idx, 0);
    assert_eq!(meta_dirty[0].page_offset, 0);
    assert_eq!(meta_dirty[1].chunk_idx, 1);
    assert_eq!(meta_dirty[1].page_offset, 0);
    assert_eq!(dirty_after.total_dirty_pages(), 2);

    // Dump dirty delta -> MUST be tiny compared to full base image!
    let delta1 = clone1.dump_dirty_delta().unwrap();
    assert!(
        delta1.len() < base_bytes.len() / 2,
        "dirty delta ({} B) should be far smaller than full image ({} B)",
        delta1.len(),
        base_bytes.len()
    );
    let delta1_info = inspect_snapshot(&delta1).unwrap();
    assert_eq!(delta1_info.image_kind, SnapshotImageKind::DirtyDelta);
    assert_eq!(delta1_info.parent_digest, base_layout.info.image_digest);

    // Restore clone2 from `(source_id, base_layout, &[delta1])` via `restore_mapped_base`!
    let mut clone2: Table<Dentry> = Table::new(Arc::clone(&domain), cfg);
    let c2_lock = clone2
        .add_named_lock_column("row_lock", LockLevel::DentryRow)
        .unwrap();
    let c2_meta = clone2
        .add_named_guarded_column::<RowMeta24>("meta", c2_lock.domain())
        .unwrap();
    let c2_pin = clone2.add_named_atomic_column::<AtomicU32>("pin").unwrap();
    let c2_name = clone2
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();

    clone2
        .restore_mapped_base(source_id, &base_layout, &[&delta1])
        .unwrap();

    // Verify chunk 2 (untouched!) AND page 1 of chunk 0 (even though slot 170
    // straddles 4080..4104!) STILL report 0 dirty pages on clone2!
    let c2_meta_dirty = c2_meta.dirty_pages_for_snapshot().unwrap();
    assert_eq!(c2_meta_dirty.len(), 2);
    assert_eq!(
        (c2_meta_dirty[0].chunk_idx, c2_meta_dirty[0].page_offset),
        (0, 0)
    );
    assert_eq!(
        (c2_meta_dirty[1].chunk_idx, c2_meta_dirty[1].page_offset),
        (1, 0)
    );
    assert!(clone2.header_dirty_pages_for_snapshot().unwrap().is_empty());
    assert!(c2_pin.dirty_pages_for_snapshot().unwrap().is_empty());
    assert!(c2_name.dirty_pages_for_snapshot().unwrap().is_empty());

    // Verify every single row of clone2 (including zeroed row 260 and straddling row 170)!
    {
        let pin = thread.pin();
        for (i, &h) in handles.iter().enumerate() {
            assert_eq!(
                c2_pin
                    .get(&pin, &clone2, h)
                    .unwrap()
                    .load(Ordering::Relaxed),
                (i as u32) + 1
            );
            assert_eq!(
                c2_name.get(&pin, &clone2, h).unwrap().hash,
                (i as u64) * 31 + 5
            );
            let rg = c2_lock.read(&clone2, h).unwrap();
            let m = *rg.read(&c2_meta);
            if i == 260 {
                assert_eq!(
                    m,
                    RowMeta24::zeroed(),
                    "zeroed base row must NOT revert to base"
                );
            } else if i == 170 {
                assert_eq!(m.id, 0x1122_3344_5566_7788);
                assert_eq!(m.flags, 0xAA55_0000 | 170);
                assert_eq!(m.mode, 0o755);
                assert_eq!(m.parent, Handle::from_raw_parts(170, 1));
            } else {
                assert_eq!(m.id, (i as u64) + 10_000);
                assert_eq!(m.flags, 0xAA55_0000 | (i as u32));
            }
        }
    }

    // And full dump of clone2 MUST equal full dump of clone1 byte-for-byte!
    assert_eq!(clone1.dump_full().unwrap(), clone2.dump_full().unwrap());
}

// ===========================================================================
// TEST 3: Multi-Generation Delta Chain (`base -> delta1 -> delta2 -> delta3`)
// ===========================================================================

#[test]
fn s2_multi_generation_delta_chain_create_release_reallocate_and_lineage() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    let cfg = TableConfig {
        chunk_shift: 4, // 16 slots/chunk
        initial_generation: 0,
        magazine_shards: 2,
        release_empty_chunks: true,
    };

    // Helper to build a table with `lock`, `val: Guarded<u64>`, `cnt: Atomic<AtomicU64>`.
    let make_tbl = || {
        let t: Table<Dentry> = Table::new(Arc::clone(&domain), cfg);
        let l = t
            .add_named_lock_column("lock", LockLevel::DentryRow)
            .unwrap();
        let v = t
            .add_named_guarded_column::<u64>("val", l.domain())
            .unwrap();
        let c = t.add_named_atomic_column::<AtomicU64>("cnt").unwrap();
        (t, l, v, c)
    };

    // --- Generation 0 (Base): 2 full chunks (32 rows: chunks 0 & 1) ---
    let (t0, _l0, v0, c0) = make_tbl();
    let mut base_handles = Vec::new();
    for i in 0..32u64 {
        let mut d = t0.alloc_draft(&thread).unwrap();
        v0.init(&mut d, 0xAAAA_0000 + i);
        c0.init(&d, |a| a.store(100 + i, Ordering::Relaxed));
        base_handles.push(d.publish());
    }
    t0.flush_for_snapshot(&mut thread);
    let base_bytes = t0.dump_full().unwrap();
    let base_layout = parse_base_layout(&base_bytes).unwrap();
    let base_src = host.mock.register_source(base_bytes.clone());

    // --- Generation 1 (delta1): restore from base, mutate row 0, release ALL of
    //     chunk 1 (Absent + gen_floor=2), and allocate new chunk 2? Actually
    //     allocating after freeing chunk 1 reuses chunk 1 (Hazard A:F8.2:
    //     released base chunk reused -> ReplaceZeroed)! Let's ALSO test releasing
    //     chunk 0 later without reallocating! ---
    let (mut t1, l1, v1, _c1) = make_tbl();
    t1.restore_mapped_base(base_src, &base_layout, &[]).unwrap();

    // Mutate row 2 in chunk 0.
    {
        let mut wg = l1.write(&t1, base_handles[2]).unwrap();
        *wg.write(&v1) = 0x1111_2222;
    }
    // Free ALL rows of chunk 1 -> flush -> chunk 1 becomes Absent (gen_floor = 2).
    for &h in &base_handles[16..32] {
        assert!(t1.free(&thread, h));
    }
    t1.flush_for_snapshot(&mut thread);
    assert_eq!(t1.chunk_directory()[1].state, ChunkState::Absent);
    assert_eq!(t1.chunk_directory()[1].gen_floor, 2);

    let delta1 = t1.dump_dirty_delta().unwrap();

    // --- Generation 2 (delta2): restore `base + delta1`, allocate 20 new rows:
    //     reuses chunk 1 (with `gen_floor = 2` -> new handles have gen = 3!)
    //     AND allocates brand new chunk 2 (`ReplaceZeroed`)! ---
    let (mut t2, l2, v2, c2) = make_tbl();
    t2.restore_mapped_base(base_src, &base_layout, &[&delta1])
        .unwrap();
    assert_eq!(t2.chunk_directory()[1].state, ChunkState::Absent);
    assert_eq!(t2.chunk_directory()[1].gen_floor, 2);

    // Simulate incremental dirty tracking reset after restore!
    let mut regions_t2 = Vec::new();
    if let Some(r) = t2.header_chunk_region(0) {
        regions_t2.push(r.id);
    }
    if let Some(r) = v2.chunk_region(0) {
        regions_t2.push(r.id);
    }
    if let Some(r) = c2.chunk_region(0) {
        regions_t2.push(r.id);
    }
    host.mock.reset_dirty_baselines(&regions_t2);

    // Mutate counter on row 3 (chunk 0 -> incremental delta2 has ONLY this page
    // on chunk 0, NOT row 2 from delta1!).
    {
        let pin = thread.pin();
        c2.get(&pin, &t2, base_handles[3])
            .unwrap()
            .store(9999, Ordering::Relaxed);
    }
    // Allocate 18 new rows: 16 fill chunk 1 (gen = 3 > old gen 1!), 2 open chunk 2!
    let mut gen2_handles = Vec::new();
    for i in 0..18u64 {
        let mut d = t2.alloc_draft(&thread).unwrap();
        // Deliberately leave `v2` default-zero on even rows to prove old base
        // bytes (`0xAAAA_00xx`) from base chunk 1 NEVER leak back (Hazard A:F8.2)!
        if i % 2 == 1 {
            v2.init(&mut d, 0x2222_0000 + i);
        }
        c2.init(&d, |a| a.store(2000 + i, Ordering::Relaxed));
        gen2_handles.push(d.publish());
    }
    for &h in &gen2_handles[..16] {
        assert_eq!(
            h.generation, 3,
            "reused chunk 1 must start at gen_floor + 1 = 3"
        );
    }
    t2.flush_for_snapshot(&mut thread);
    let delta2 = t2.dump_dirty_delta().unwrap();

    // --- Generation 3 (delta3): incremental pass on the SAME live table `t2`!
    //     Mark delta baseline, reset mock dirty baselines, mutate 1 row in
    //     chunk 2 (OverlayExisting over ReplaceZeroed!), and dump delta3! ---
    let d2_info = inspect_snapshot(&delta2).unwrap();
    t2.mark_delta_baseline(d2_info.image_digest);
    let mut all_t2_regions = Vec::new();
    for ci in 0..3 {
        if let Some(r) = t2.header_chunk_region(ci) {
            all_t2_regions.push(r.id);
        }
        if let Some(r) = v2.chunk_region(ci) {
            all_t2_regions.push(r.id);
        }
        if let Some(r) = c2.chunk_region(ci) {
            all_t2_regions.push(r.id);
        }
    }
    host.mock.reset_dirty_baselines(&all_t2_regions);
    {
        let mut wg = l2.write(&t2, gen2_handles[17]).unwrap();
        *wg.write(&v2) = 0x3333_4444;
    }
    let delta3 = t2.dump_dirty_delta().unwrap();

    // --- Verify FULL chain restore in BOTH mapped-base AND full-in-memory modes! ---
    for mapped in [true, false] {
        let (mut tr, lr, vr, cr) = make_tbl();
        if mapped {
            tr.restore_mapped_base(base_src, &base_layout, &[&delta1, &delta2, &delta3])
                .unwrap();
        } else {
            tr.restore_full_with_deltas(&base_bytes, &[&delta1, &delta2, &delta3])
                .unwrap();
        }

        // Old chunk 1 handles (gen 1) MUST be rejected!
        for &old_h in &base_handles[16..32] {
            assert!(!tr.is_live(old_h));
        }
        // Chunk 0 live rows preserve base + delta1 + delta2 mutations!
        assert_eq!(
            *lr.read(&tr, base_handles[2]).unwrap().read(&vr),
            0x1111_2222
        );
        assert_eq!(
            *lr.read(&tr, base_handles[5]).unwrap().read(&vr),
            0xAAAA_0005
        );
        {
            let pin = thread.pin();
            assert_eq!(
                cr.get(&pin, &tr, base_handles[3])
                    .unwrap()
                    .load(Ordering::Relaxed),
                9999
            );
        }
        // Chunk 1 & 2 new rows: even rows MUST be 0 (NO base byte leakage!),
        // odd rows preserve delta2, row 17 preserves delta3!
        for (i, &h) in gen2_handles.iter().enumerate() {
            assert!(tr.is_live(h));
            let val = *lr.read(&tr, h).unwrap().read(&vr);
            let expected = if i == 17 {
                0x3333_4444
            } else if i % 2 == 1 {
                0x2222_0000 + i as u64
            } else {
                0
            };
            assert_eq!(
                val, expected,
                "row {i} (mapped={mapped}) leaked stale base bytes or lost delta!"
            );
            let pin = thread.pin();
            assert_eq!(
                cr.get(&pin, &tr, h).unwrap().load(Ordering::Relaxed),
                2000 + i as u64
            );
        }
        assert_eq!(tr.dump_full().unwrap(), t2.dump_full().unwrap());
    }

    // Verify parent digest mismatch is cleanly rejected!
    let (other_t, _, _, _) = make_tbl();
    let other_base = other_t.dump_full().unwrap();
    let other_layout = parse_base_layout(&other_base).unwrap();
    let other_src = host.mock.register_source(other_base);
    let (mut bad_t, _, _, _) = make_tbl();
    let err = bad_t
        .restore_mapped_base(other_src, &other_layout, &[&delta1])
        .unwrap_err();
    assert!(matches!(err, PersistError::ParentDigestMismatch { .. }));
}

// ===========================================================================
// TEST 4: Burst Create/Delete -> Flush -> Dump -> Restore -> Alloc (ABA & Free Reuse)
// ===========================================================================

#[test]
fn s2_burst_create_delete_restore_prevents_aba_and_recycles_partial_chunks() {
    let _host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    let cfg = TableConfig {
        chunk_shift: 5, // 32 slots/chunk
        initial_generation: 0,
        magazine_shards: 4,
        release_empty_chunks: true,
    };
    let t1: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let l1 = t1
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let v1 = t1
        .add_named_guarded_column::<u64>("payload", l1.domain())
        .unwrap();

    // Burst: allocate 5 chunks (160 rows).
    let mut all = Vec::new();
    for i in 0..160u64 {
        let mut d = t1.alloc_draft(&thread).unwrap();
        v1.init(&mut d, 0xBEEF_0000 + i);
        all.push(d.publish());
    }

    // Cycle chunk 0 twice so its gen_floor climbs to >= 4!
    for &h in &all[0..32] {
        assert!(t1.free(&thread, h));
    }
    t1.flush_for_snapshot(&mut thread);
    assert_eq!(t1.chunk_directory()[0].state, ChunkState::Absent);
    assert_eq!(t1.chunk_directory()[0].gen_floor, 2);

    // Reallocate 32 rows (reuses chunk 0 with gen = 3), then free them all again -> gen_floor = 4!
    let mut round2 = Vec::new();
    for i in 0..32u64 {
        let mut d = t1.alloc_draft(&thread).unwrap();
        v1.init(&mut d, 0xCAFE_0000 + i);
        round2.push(d.publish());
    }
    for &h in &round2 {
        assert_eq!(h.generation, 3);
        assert!(t1.free(&thread, h));
    }
    // Also free ALL of chunk 2 (64..96) and HALF of chunk 1 (even indices in 32..64).
    for &h in &all[64..96] {
        assert!(t1.free(&thread, h));
    }
    for idx in (32..64).step_by(2) {
        assert!(t1.free(&thread, all[idx]));
    }
    t1.flush_for_snapshot(&mut thread);

    assert_eq!(t1.chunk_directory()[0].state, ChunkState::Absent);
    assert_eq!(t1.chunk_directory()[0].gen_floor, 4);
    assert_eq!(t1.chunk_directory()[1].state, ChunkState::Present);
    assert_eq!(t1.chunk_directory()[1].live_count, 16);
    assert_eq!(t1.chunk_directory()[2].state, ChunkState::Absent);
    assert_eq!(t1.chunk_directory()[2].gen_floor, 2);

    let snap = t1.dump_full().unwrap();

    // Restore into fresh table `t2`!
    let mut t2: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let l2 = t2
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let v2 = t2
        .add_named_guarded_column::<u64>("payload", l2.domain())
        .unwrap();
    t2.restore_full(&snap).unwrap();
    assert_eq!(t2.stats().live_rows, 16 + 64); // 16 in chunk 1 + 64 in chunks 3 & 4

    // First 16 allocations MUST cleanly recycle the 16 free slots in partially-filled
    // chunk 1 (indices 32, 34, ..., 62) with `generation == 3` AND zero-initialized
    // payload (NO stale `0xBEEF_00xx` or mock `0xA5` poison bytes!).
    let mut recycled = Vec::new();
    for _ in 0..16 {
        let h = t2.alloc(&thread).unwrap();
        assert!(
            (32..64).contains(&h.index) && h.index.is_multiple_of(2),
            "expected recycling even slot in chunk 1, got {h:?}"
        );
        assert_eq!(
            h.generation, 3,
            "recycled slot must advance generation to 3"
        );
        let rg = l2.read(&t2, h).unwrap();
        assert_eq!(
            *rg.read(&v2),
            0,
            "recycled slot MUST be cleanly zero-initialized on reuse"
        );
        recycled.push(h);
    }

    // Next allocation MUST reuse Absent chunk 0 with `gen_floor == 4` -> new
    // handle has `generation == 5`, rejecting BOTH round1 (gen 1) and round2 (gen 3)
    // handles (no ABA across snapshot/restore!).
    let h_new_c0 = t2.alloc(&thread).unwrap();
    assert!(h_new_c0.index < 32);
    assert_eq!(h_new_c0.generation, 5);
    assert!(!t2.is_live(all[h_new_c0.index as usize]));
    assert!(!t2.is_live(round2[h_new_c0.index as usize]));
    assert!(t2.is_live(h_new_c0));
    assert_eq!(*l2.read(&t2, h_new_c0).unwrap().read(&v2), 0);

    // Free every single live row in `t2` and flush -> live_rows == 0, present_chunks == 0!
    let mut all_live = Vec::new();
    t2.for_each_live(|h| all_live.push(h));
    assert_eq!(all_live.len(), t2.stats().live_rows);
    for h in all_live {
        assert!(t2.free(&thread, h));
    }
    t2.flush_for_snapshot(&mut thread);
    assert_eq!(t2.stats().live_rows, 0);
    assert_eq!(t2.stats().present_chunks, 0);
}

#[test]
fn s2_audit_5_strictly_linear_delta_parent_digest_lineage() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    let cfg = TableConfig {
        chunk_shift: 4,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let make_tbl = || {
        let t: Table<Task> = Table::new(Arc::clone(&domain), cfg);
        let l = t
            .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
            .unwrap();
        let v = t.add_named_guarded_column::<u64>("v", l.domain()).unwrap();
        (t, l, v)
    };

    let (base_t, _, base_v) = make_tbl();
    let mut d0 = base_t.alloc_draft(&thread).unwrap();
    base_v.init(&mut d0, 100);
    let h0 = d0.publish();
    let mut d1 = base_t.alloc_draft(&thread).unwrap();
    base_v.init(&mut d1, 200);
    let h1 = d1.publish();
    base_t.flush_for_snapshot(&mut thread);

    let base_bytes = base_t.dump_full().unwrap();
    let base_layout = parse_base_layout(&base_bytes).unwrap();
    let base_src = host.mock.register_source(base_bytes.clone());

    // Branch TWO sibling deltas directly from the SAME `base`!
    let (mut clone_a, la, va) = make_tbl();
    clone_a
        .restore_mapped_base(base_src, &base_layout, &[])
        .unwrap();
    *la.write(&clone_a, h0).unwrap().write(&va) = 101;
    let delta_a = clone_a.dump_dirty_delta().unwrap();

    let (mut clone_b, lb, vb) = make_tbl();
    clone_b
        .restore_mapped_base(base_src, &base_layout, &[])
        .unwrap();
    *lb.write(&clone_b, h1).unwrap().write(&vb) = 202;
    let delta_b = clone_b.dump_dirty_delta().unwrap();

    let da_digest = inspect_snapshot(&delta_a).unwrap().image_digest;
    assert_eq!(
        inspect_snapshot(&delta_a).unwrap().parent_digest,
        base_layout.info.image_digest
    );
    assert_eq!(
        inspect_snapshot(&delta_b).unwrap().parent_digest,
        base_layout.info.image_digest
    );

    // Passing sibling deltas `[delta_a, delta_b]` MUST be rejected (Hazard A:F8.2)!
    let (mut dst_full, _, _) = make_tbl();
    assert_eq!(
        dst_full
            .restore_full_with_deltas(&base_bytes, &[&delta_a, &delta_b])
            .unwrap_err(),
        PersistError::ParentDigestMismatch {
            expected: da_digest,
            found: base_layout.info.image_digest,
        }
    );

    let (mut dst_mapped, _, _) = make_tbl();
    assert_eq!(
        dst_mapped
            .restore_mapped_base(base_src, &base_layout, &[&delta_a, &delta_b])
            .unwrap_err(),
        PersistError::ParentDigestMismatch {
            expected: da_digest,
            found: base_layout.info.image_digest,
        }
    );
}
