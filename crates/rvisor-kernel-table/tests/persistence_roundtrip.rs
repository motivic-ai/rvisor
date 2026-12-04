//! Package S2 persistence tests: full round-trip across all column kinds and Linux E2E.

mod persistence_common;

use core::sync::atomic::{AtomicU32, Ordering};
use persistence_common::{
    AtomicCounters, DualPayload, FrozenLabel48, PrivateRegs, RowMeta24, make_label, router_host,
};
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::{Task, WaitEntry, WaitQueue};
use rvisor_kernel_table::{
    CachePadded, ChunkState, ColumnKind, GlobalLock, Handle, ListHead, ListLinks, MAX_LIVE_GEN,
    OwnershipState, PersistError, QuiescenceDomain, RETIRED_GEN, SnapshotImageKind, Table,
    TableConfig, TableSet, inspect_snapshot,
};
use std::sync::Arc;

#[cfg(target_os = "linux")]
use core::sync::atomic::AtomicU64;
#[cfg(target_os = "linux")]
use persistence_common::LinuxHostScope;
#[cfg(target_os = "linux")]
use rvisor_kernel_core::kind::Dentry;
#[cfg(target_os = "linux")]
use rvisor_kernel_table::{SNAPSHOT_PAGE_SIZE, parse_base_layout};

// ===========================================================================
// TEST 1: Full Round-Trip Dump & Restore Across ALL Column Kinds
// ===========================================================================

#[test]
fn s2_full_roundtrip_all_column_kinds_retired_gen_floor_and_unlocked_locks() {
    let _host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let set = TableSet::new(Arc::clone(&domain));

    // Container table (`WaitQueue`) so we can exercise `OwnerColumn` +
    // `ContainerGuardedColumn` on the main table!
    let q_cfg = TableConfig {
        chunk_shift: 4, // 16 slots/chunk
        initial_generation: 0,
        magazine_shards: 2,
        release_empty_chunks: true,
    };
    let q_table: Table<WaitQueue> = set.create_table(q_cfg);
    let q_lock = q_table
        .add_named_lock_column("q_lock", LockLevel::WaitQueue)
        .unwrap();
    let q_head = q_table
        .add_named_guarded_column::<ListHead<WaitEntry>>("q_head", q_lock.domain())
        .unwrap();
    let q_handle = q_table.alloc(&thread).unwrap();

    // Global lock for `DualGuardedColumn`.
    let global_lock = GlobalLock::new(LockLevel::ProcessTree);

    // Main table (`WaitEntry`) with EVERY single column kind attached!
    let cfg = TableConfig {
        chunk_shift: 4, // 16 slots/chunk -> easy multi-chunk tests
        initial_generation: 0,
        magazine_shards: 2,
        release_empty_chunks: true,
    };
    let src_table: Table<WaitEntry> = set.create_table(cfg);
    let src_lock_dense = src_table
        .add_named_lock_column("lock_dense", LockLevel::SignalHandlers)
        .unwrap();
    let src_lock_padded = src_table
        .add_named_padded_lock_column("lock_padded", LockLevel::ThreadGroupSignal)
        .unwrap();
    let src_atomic = src_table
        .add_named_atomic_column::<AtomicCounters>("atomic_counters")
        .unwrap();
    let src_padded_pin = src_table
        .add_named_atomic_column::<CachePadded<AtomicU32>>("padded_pin")
        .unwrap();
    let src_guarded = src_table
        .add_named_guarded_column::<RowMeta24>("guarded_meta", src_lock_dense.domain())
        .unwrap();
    let src_owner = src_table.add_named_owner_column("owner", &q_lock).unwrap();
    let src_cguarded = src_table
        .add_named_container_guarded_column::<WaitQueue, ListLinks<WaitEntry>>(
            "container_links",
            &q_lock,
        )
        .unwrap();
    let src_dual = src_table
        .add_named_dual_guarded_column::<DualPayload>(
            "dual_payload",
            global_lock.domain(),
            src_lock_padded.domain(),
        )
        .unwrap();
    let src_ownership = src_table
        .add_named_ownership_column("task_ownership")
        .unwrap();
    let src_private = src_table
        .add_named_private_column::<PrivateRegs>("private_regs")
        .unwrap();
    let src_frozen = src_table
        .add_named_frozen_column::<FrozenLabel48>("frozen_label")
        .unwrap();

    // Verify persistence classification on every column descriptor!
    assert!(!src_lock_dense.descriptor().persisted);
    assert_eq!(src_lock_dense.descriptor().kind, ColumnKind::LockDense);
    assert!(!src_lock_padded.descriptor().persisted);
    assert_eq!(src_lock_padded.descriptor().kind, ColumnKind::LockPadded);
    assert!(src_atomic.descriptor().persisted);
    assert_eq!(src_atomic.descriptor().kind, ColumnKind::Atomic);
    assert!(
        !src_atomic.descriptor().direct_map_compatible,
        "AtomicCounters embeds SeqLock so direct_map_compatible MUST be false"
    );
    assert!(src_padded_pin.descriptor().persisted);
    assert_eq!(src_padded_pin.descriptor().elem_size, 4);
    assert_eq!(src_padded_pin.descriptor().elem_stride, 64);
    assert!(src_padded_pin.descriptor().direct_map_compatible);
    assert_eq!(src_guarded.descriptor().kind, ColumnKind::Guarded);
    assert_eq!(src_owner.descriptor().kind, ColumnKind::Owner);
    assert_eq!(src_cguarded.descriptor().kind, ColumnKind::ContainerGuarded);
    assert_eq!(src_dual.descriptor().kind, ColumnKind::DualGuarded);
    assert_eq!(src_ownership.descriptor().kind, ColumnKind::Ownership);
    assert!(
        !src_ownership.descriptor().direct_map_compatible,
        "OwnershipWord requires <= 3 validation so direct_map_compatible MUST be false"
    );
    assert_eq!(src_private.descriptor().kind, ColumnKind::Private);
    assert_eq!(src_frozen.descriptor().kind, ColumnKind::Frozen);

    let schema = src_table.schema_descriptor();
    assert_eq!(
        schema.kind_id,
        <WaitEntry as rvisor_kernel_core::ObjectKind>::KIND_ID
    );
    assert_eq!(schema.kind_name, "wait_entry");
    assert_eq!(schema.schema_version, 1);
    assert_eq!(schema.chunk_shift, 4);
    assert!(schema.header.persisted);
    assert_eq!(
        schema.columns.len(),
        9,
        "only the 9 persisted columns; 0 locks"
    );
    assert!(
        schema
            .columns
            .iter()
            .all(|c| c.persisted && !c.kind.is_lock())
    );
    assert_eq!(
        src_table.all_column_descriptors().len(),
        1 + 9 + 2,
        "header + 9 persisted + 2 locks"
    );

    // Allocate 3 full chunks (48 rows: chunks 0, 1, 2).
    let mut handles = Vec::new();
    for i in 0..48u64 {
        let mut draft = src_table.alloc_draft(&thread).unwrap();
        src_atomic.init(&draft, |a| {
            a.pins.store((i as u32) + 10, Ordering::Relaxed);
            a.hits.store(i * 1000 + 7, Ordering::Relaxed);
        });
        src_padded_pin.init(&draft, |p| {
            p.value.store((i as u32) * 3 + 1, Ordering::Relaxed);
        });
        src_guarded.init(
            &mut draft,
            RowMeta24 {
                id: 1000 + i,
                flags: (i as u32) ^ 0x55AA,
                mode: 0o644,
                parent: Handle::from_raw_parts(i as u32, 3),
            },
        );
        src_dual.init(
            &mut draft,
            DualPayload {
                group_id: i + 500,
                seq: i * 11,
            },
        );
        src_private.init(
            &mut draft,
            PrivateRegs {
                pc: 0x4000_0000 + i * 16,
                sp: 0x7FFF_0000 - i * 32,
                syscall_nr: (i as u32) % 300,
                phase: 2,
            },
        );
        src_frozen.init(&mut draft, make_label(&format!("row-{i:02}"), i * 97 + 1));
        handles.push(draft.publish());
    }

    // Link rows 0, 1, 2 into container `q_handle` (exercises Owner + ContainerGuarded).
    {
        let mut qg = q_lock.write(&q_table, q_handle).unwrap();
        let mut head = *qg.read(&q_head);
        for &h in &handles[0..3] {
            head.push_back_container(&mut qg, &src_owner, &src_table, &src_cguarded, h);
        }
        *qg.write(&q_head) = head;
    }

    // Bind & park ownership on row 0 (`Parked`), bind & keep `Running` on row 1
    // initially to verify `dump_full` cleanly rejects non-quiesced `Running`
    // private rows, leave row 2 `Unbound`.
    let owner0 = src_ownership.bind_owner(&src_table, handles[0]).unwrap();
    let _parked0 = owner0.park(&src_ownership, &src_table);
    let owner1 = src_ownership.bind_owner(&src_table, handles[1]).unwrap();

    // Update a DualGuarded row under BOTH locks and mutate a Guarded row under
    // its row lock.
    {
        let mut g_glob = global_lock.write();
        let mut g_row = src_lock_padded.write(&src_table, handles[2]).unwrap();
        let dp = src_dual
            .write_with_both(&mut g_glob, &mut g_row, &src_table, handles[2])
            .unwrap();
        dp.seq = 0xCAFE_BABE;
    }
    {
        let mut g = src_lock_dense.write(&src_table, handles[2]).unwrap();
        g.write(&src_guarded).flags = 0xDEAD_BEEF;
    }

    // Free ALL rows of chunk 1 (indices 16..32) so chunk 1 becomes Absent with
    // `gen_floor >= 2`! Also free row 5 in chunk 0 (stale handle in live chunk).
    let stale_chunk0 = handles[5];
    assert!(src_table.free(&thread, stale_chunk0));
    let stale_chunk1: Vec<_> = handles[16..32].to_vec();
    for &h in &stale_chunk1 {
        assert!(src_table.free(&thread, h));
    }

    src_table.flush_for_snapshot(&mut thread);
    assert!(src_table.is_quiesced_for_snapshot());

    // While row 1's `PrivateOwner` is still `Running` (not parked at STW safe
    // point), `dump_full` MUST return `Err(PersistError::NotQuiesced)` instead
    // of aliasing UB!
    assert_eq!(
        src_table.dump_full().unwrap_err(),
        PersistError::NotQuiesced
    );
    // Now park row 1 at the STW safe point so all live private rows are `Parked`
    // or `Unbound`.
    let _parked1 = owner1.park(&src_ownership, &src_table);

    let dir_before = src_table.chunk_directory();
    assert_eq!(dir_before[0].state, ChunkState::Present);
    assert_eq!(dir_before[1].state, ChunkState::Absent);
    assert!(
        dir_before[1].gen_floor >= 2,
        "chunk 1 must keep gen_floor >= 2"
    );
    assert_eq!(dir_before[2].state, ChunkState::Present);

    // Dump full snapshot TWICE -> must be byte-for-byte identical!
    let full_bytes_a = src_table.dump_full().unwrap();
    let full_bytes_b = src_table.dump_full().unwrap();
    assert_eq!(
        full_bytes_a, full_bytes_b,
        "dump_full must be 100% deterministic"
    );

    let info = inspect_snapshot(&full_bytes_a).unwrap();
    assert_eq!(info.image_kind, SnapshotImageKind::Full);
    assert_eq!(info.schema, schema);
    assert_eq!(info.chunk_directory[1].state, ChunkState::Absent);
    assert_eq!(info.chunk_directory[1].gen_floor, dir_before[1].gen_floor);

    // Also test restoring into a table with DIFFERENT lock column layout (swap
    // dense <-> padded!) to prove lock columns are NEVER persisted and ALWAYS
    // reinitialize freshly unlocked!
    let mut dst_table: Table<WaitEntry> = set.create_table(cfg);
    // Deliberately swap dense/padded lock columns AND change lock names!
    let dst_lock_dense = dst_table
        .add_named_padded_lock_column("new_lock_1", LockLevel::SignalHandlers)
        .unwrap();
    let dst_lock_padded = dst_table
        .add_named_lock_column("new_lock_2", LockLevel::ThreadGroupSignal)
        .unwrap();
    let dst_atomic = dst_table
        .add_named_atomic_column::<AtomicCounters>("atomic_counters")
        .unwrap();
    let dst_padded_pin = dst_table
        .add_named_atomic_column::<CachePadded<AtomicU32>>("padded_pin")
        .unwrap();
    let dst_guarded = dst_table
        .add_named_guarded_column::<RowMeta24>("guarded_meta", dst_lock_dense.domain())
        .unwrap();
    let dst_owner = dst_table.add_named_owner_column("owner", &q_lock).unwrap();
    let dst_cguarded = dst_table
        .add_named_container_guarded_column::<WaitQueue, ListLinks<WaitEntry>>(
            "container_links",
            &q_lock,
        )
        .unwrap();
    let dst_dual = dst_table
        .add_named_dual_guarded_column::<DualPayload>(
            "dual_payload",
            global_lock.domain(),
            dst_lock_padded.domain(),
        )
        .unwrap();
    let dst_ownership = dst_table
        .add_named_ownership_column("task_ownership")
        .unwrap();
    let dst_private = dst_table
        .add_named_private_column::<PrivateRegs>("private_regs")
        .unwrap();
    let dst_frozen = dst_table
        .add_named_frozen_column::<FrozenLabel48>("frozen_label")
        .unwrap();

    // Holding an exclusive write guard on `src_lock_dense` (which guards
    // `src_guarded`) MUST cause `dump_full` to cleanly return `PersistError::Busy`
    // instead of UB!
    {
        let _held_write = src_lock_dense.write(&src_table, handles[3]).unwrap();
        assert!(matches!(src_table.dump_full(), Err(PersistError::Busy(_))));
    }

    // Holding a shared READ guard on `src_lock_dense` (and an exclusive write
    // guard on `src_lock_padded`, which leaves `src_dual` readable under
    // `global_lock`) sets non-zero lock bits in memory while still permitting
    // sound snapshot reads — prove those lock bits NEVER leak into snapshot
    // bytes and that restored locks start freshly unlocked!
    let full_while_locked = {
        let _held_padded_write = src_lock_padded.write(&src_table, handles[3]).unwrap();
        let _held_read = src_lock_dense.read(&src_table, handles[3]).unwrap();
        src_table.dump_full().unwrap()
    };
    assert_eq!(
        full_while_locked, full_bytes_a,
        "held lock bits MUST NOT leak into snapshot bytes!"
    );

    let restored_info = dst_table.restore_full(&full_while_locked).unwrap();
    assert_eq!(restored_info.image_digest, info.image_digest);

    // Re-dumping the restored table MUST produce the EXACT same bytes & digest!
    let re_dumped = dst_table.dump_full().unwrap();
    assert_eq!(
        re_dumped, full_bytes_a,
        "restored table dump_full must be byte-for-byte identical to original"
    );

    // Verify stats, ChunkDirectory, stale handles, and EVERY column of EVERY live row!
    assert_eq!(dst_table.stats().live_rows, 31); // 48 - 16 - 1
    let dir_after = dst_table.chunk_directory();
    assert_eq!(dir_after[0].state, ChunkState::Present);
    assert_eq!(dir_after[0].live_count, 15);
    assert_eq!(dir_after[1].state, ChunkState::Absent);
    assert_eq!(dir_after[1].gen_floor, dir_before[1].gen_floor);
    assert_eq!(dir_after[2].state, ChunkState::Present);
    assert_eq!(dir_after[2].live_count, 16);

    // Stale handles MUST be rejected!
    assert!(!dst_table.is_live(stale_chunk0));
    for &h in &stale_chunk1 {
        assert!(!dst_table.is_live(h));
    }

    // Row 3 lock MUST start freshly unlocked (can take exclusive write guard immediately)!
    {
        let wg = dst_lock_dense.write(&dst_table, handles[3]).unwrap();
        assert_eq!(wg.read(&dst_guarded).id, 1003);
    }

    // Verify all 31 live rows across all persisted columns!
    for (i, &h) in handles.iter().enumerate() {
        if i == 5 || (16..32).contains(&i) {
            continue;
        }
        assert!(
            dst_table.is_live(h),
            "row {i} must remain live with exact handle"
        );
        {
            let pin = thread.pin();
            let a = dst_atomic.get(&pin, &dst_table, h).unwrap();
            assert_eq!(a.pins.load(Ordering::Relaxed), (i as u32) + 10);
            assert_eq!(a.hits.load(Ordering::Relaxed), (i as u64) * 1000 + 7);
            let p = dst_padded_pin.get(&pin, &dst_table, h).unwrap();
            assert_eq!(p.value.load(Ordering::Relaxed), (i as u32) * 3 + 1);
            let f = dst_frozen.get(&pin, &dst_table, h).unwrap();
            assert_eq!(*f, make_label(&format!("row-{i:02}"), (i as u64) * 97 + 1));
        }
        {
            let rg = dst_lock_dense.read(&dst_table, h).unwrap();
            let m = rg.read(&dst_guarded);
            assert_eq!(m.id, 1000 + i as u64);
            let expected_flags = if i == 2 {
                0xDEAD_BEEF
            } else {
                (i as u32) ^ 0x55AA
            };
            assert_eq!(m.flags, expected_flags);
            assert_eq!(m.mode, 0o644);
            assert_eq!(m.parent, Handle::from_raw_parts(i as u32, 3));
        }
        {
            let g_glob = global_lock.read();
            let dp = dst_dual.read_with_either(&g_glob, &dst_table, h).unwrap();
            assert_eq!(dp.group_id, i as u64 + 500);
            let expected_seq = if i == 2 { 0xCAFE_BABE } else { (i as u64) * 11 };
            assert_eq!(dp.seq, expected_seq);
        }
    }

    // Verify ContainerGuarded + OwnerColumn on rows 0, 1, 2!
    {
        let qg = q_lock.read(&q_table, q_handle).unwrap();
        assert_eq!(dst_owner.owner_of(&dst_table, handles[0]), Some(q_handle));
        assert_eq!(dst_owner.owner_of(&dst_table, handles[1]), Some(q_handle));
        assert_eq!(dst_owner.owner_of(&dst_table, handles[2]), Some(q_handle));
        assert_eq!(
            dst_owner.owner_of(&dst_table, handles[3]),
            Some(Handle::INVALID)
        );
        let l0 = dst_cguarded.read(&qg, &dst_owner, &dst_table, handles[0]);
        let l1 = dst_cguarded.read(&qg, &dst_owner, &dst_table, handles[1]);
        let l2 = dst_cguarded.read(&qg, &dst_owner, &dst_table, handles[2]);
        assert_eq!(l0.prev, Handle::INVALID);
        assert_eq!(l0.next, handles[1]);
        assert_eq!(l1.prev, handles[0]);
        assert_eq!(l1.next, handles[2]);
        assert_eq!(l2.prev, handles[1]);
        assert_eq!(l2.next, Handle::INVALID);
    }

    // Verify OwnershipColumn + PrivateColumn on rows 0 (`Parked`), 1 (`Parked`), 2 (`Unbound`)!
    assert_eq!(
        dst_ownership.state_of(&dst_table, handles[0]),
        Some(OwnershipState::Parked)
    );
    assert_eq!(
        dst_ownership.state_of(&dst_table, handles[1]),
        Some(OwnershipState::Parked)
    );
    assert_eq!(
        dst_ownership.state_of(&dst_table, handles[2]),
        Some(OwnershipState::Unbound)
    );
    {
        let claim0 = dst_ownership.try_claim(&dst_table, handles[0]).unwrap();
        let regs0 = dst_private.get_claimed(&claim0);
        assert_eq!(regs0.pc, 0x4000_0000);
        assert_eq!(regs0.phase, 2);
    }
    // Resume restored parked owner cleanly and read/write private column!
    let mut resumed0 = dst_ownership
        .resume_restored_parked(&dst_table, handles[0])
        .unwrap();
    assert_eq!(dst_private.get(&resumed0).pc, 0x4000_0000);
    dst_private.get_mut(&mut resumed0).phase = 9;
    resumed0.unbind(&dst_ownership, &dst_table);

    // Also test retired saturation slot (`RETIRED_GEN`) survival across dump/restore!
    let sat_cfg = TableConfig {
        chunk_shift: 3,                       // 8 slots/chunk
        initial_generation: MAX_LIVE_GEN - 1, // starts 1 step before saturation!
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let sat_src: Table<Task> = Table::new(Arc::clone(&domain), sat_cfg);
    let sat_val_src = sat_src.add_named_frozen_column::<u64>("val").unwrap();
    let mut d0 = sat_src.alloc_draft(&thread).unwrap();
    sat_val_src.init(&mut d0, 111);
    let h_retire = d0.publish();
    assert_eq!(h_retire.generation, MAX_LIVE_GEN);
    let mut d1 = sat_src.alloc_draft(&thread).unwrap();
    sat_val_src.init(&mut d1, 222);
    let h_keep = d1.publish();
    assert!(sat_src.free(&thread, h_retire));
    sat_src.flush_for_snapshot(&mut thread);
    assert_eq!(sat_src.generation_of(h_retire.index), Some(RETIRED_GEN));
    assert_eq!(sat_src.stats().retired_rows, 1);

    let sat_bytes = sat_src.dump_full().unwrap();
    let mut sat_dst: Table<Task> = Table::new(Arc::clone(&domain), sat_cfg);
    let sat_val_dst = sat_dst.add_named_frozen_column::<u64>("val").unwrap();
    sat_dst.restore_full(&sat_bytes).unwrap();

    assert_eq!(sat_dst.generation_of(h_retire.index), Some(RETIRED_GEN));
    assert!(!sat_dst.is_live(h_retire));
    assert!(sat_dst.is_live(h_keep));
    assert_eq!(sat_dst.stats().live_rows, 1);
    assert_eq!(sat_dst.stats().retired_rows, 1);
    {
        let pin = thread.pin();
        assert_eq!(*sat_val_dst.get(&pin, &sat_dst, h_keep).unwrap(), 222);
    }
    // Allocate all remaining 6 free slots in chunk 0 -> slot 0 (`h_retire.index`)
    // MUST NEVER be reallocated!
    let mut fresh = Vec::new();
    for _ in 0..6 {
        let h = sat_dst.alloc(&thread).unwrap();
        assert_ne!(
            h.index, h_retire.index,
            "retired slot must never be reallocated"
        );
        fresh.push(h);
    }
    // 7th allocation must open chunk 1 (index >= 8)!
    let h_chunk1 = sat_dst.alloc(&thread).unwrap();
    assert!(h_chunk1.index >= 8);
}

// ===========================================================================
// TEST 6: Real Linux `MAP_PRIVATE` + `PAGEMAP_SCAN` (`vec_len <= 512`) E2E!
// ===========================================================================

#[cfg(target_os = "linux")]
#[test]
fn s2_linux_real_map_private_and_pagemap_scan_end_to_end() {
    let host = router_host();
    let _scope = LinuxHostScope::enter();
    let tmp = tempfile::Builder::new()
        .prefix("rvisor-s2-linux-e2e-")
        .tempdir()
        .expect("create unique temp dir");

    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    // 1024 slots/chunk:
    // - Header: 1024 * 4 B = 4 KiB (1 page/chunk)
    // - Guarded u64: 1024 * 8 B = 8 KiB (2 pages/chunk)
    // - Frozen FrozenLabel48: 1024 * 48 B = 48 KiB (12 pages/chunk)
    let cfg = TableConfig {
        chunk_shift: 10,
        initial_generation: 0,
        magazine_shards: 2,
        release_empty_chunks: true,
    };

    let base_tbl: Table<Dentry> = Table::new(Arc::clone(&domain), cfg);
    let b_lock = base_tbl
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let b_val = base_tbl
        .add_named_guarded_column::<u64>("val", b_lock.domain())
        .unwrap();
    let b_name = base_tbl
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();

    // Populate 3 chunks (3072 rows).
    let mut handles = Vec::with_capacity(3072);
    for i in 0..3072u64 {
        let mut d = base_tbl.alloc_draft(&thread).unwrap();
        b_val.init(&mut d, 0xF00D_0000 + i);
        b_name.init(&mut d, make_label(&format!("linux-{i:04}"), i * 29 + 3));
        handles.push(d.publish());
    }
    base_tbl.flush_for_snapshot(&mut thread);

    let base_bytes = base_tbl.dump_full().unwrap();
    let base_layout = parse_base_layout(&base_bytes).unwrap();
    let source_id = host
        .linux
        .register_temp_file(&tmp, "table_base.rvtb", &base_bytes);

    // 1. Restore clone1 via REAL Linux `mmap(MAP_PRIVATE)`!
    let host_ps = host.linux.page_size();
    let pages_per_host_page = host_ps / SNAPSHOT_PAGE_SIZE;

    let mut clone1: Table<Dentry> = Table::new(Arc::clone(&domain), cfg);
    let c1_lock = clone1
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let c1_val = clone1
        .add_named_guarded_column::<u64>("val", c1_lock.domain())
        .unwrap();
    let c1_name = clone1
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();

    clone1
        .restore_mapped_base(source_id, &base_layout, &[])
        .unwrap();

    // True lazy Header restore (Fix #6): clean `MAP_PRIVATE` Header pages MUST
    // remain genuinely unfaulted (`PM_PRESENT == 0` in `/proc/self/pagemap`)
    // immediately after `restore_mapped_base` before any row is accessed!
    for ci in 0..3 {
        let hdr_reg = clone1.header_chunk_region(ci).unwrap();
        assert!(
            !host.linux.is_first_page_present(hdr_reg.id),
            "clean mapped-base Header chunk {ci} MUST stay unfaulted after restore_mapped_base"
        );
    }

    // Read ALL 3072 rows (faulting in read-only file-backed PTEs!) and verify
    // Linux `PAGEMAP_SCAN` reports EXACTLY 0 dirty pages!
    {
        let pin = thread.pin();
        for (i, &h) in handles.iter().enumerate() {
            assert_eq!(
                *c1_lock.read(&clone1, h).unwrap().read(&c1_val),
                0xF00D_0000 + i as u64
            );
            assert_eq!(
                c1_name.get(&pin, &clone1, h).unwrap().hash,
                (i as u64) * 29 + 3
            );
        }
    }

    let scan_before = host.linux.pagemap_scan_calls();
    let pread_before = host.linux.pread_fallback_calls();
    let dirty0 = clone1.dirty_pages_for_snapshot().unwrap();
    assert_eq!(
        dirty0.total_dirty_pages(),
        0,
        "read-only faulted MAP_PRIVATE base chunks MUST have 0 OS dirty pages"
    );

    // 2. Mutate 1 single row: chunk 1, slot 600 (byte offset 600 * 8 = 4800).
    let target_idx = 1024 + 600;
    let target_host_page_off = ((600 * 8) / host_ps) * host_ps;
    {
        let mut wg = c1_lock.write(&clone1, handles[target_idx]).unwrap();
        *wg.write(&c1_val) = 0x5555_AAAA_1234_5678;
    }

    let dirty1 = clone1.dirty_pages_for_snapshot().unwrap();
    assert!(
        dirty1.header_dirty_pages.is_empty(),
        "Header MUST have 0 OS dirty pages"
    );
    assert!(
        c1_name.dirty_pages_for_snapshot().unwrap().is_empty(),
        "untouched FrozenColumn MUST have 0 OS dirty pages"
    );
    let val_dirty = c1_val.dirty_pages_for_snapshot().unwrap();
    assert_eq!(
        val_dirty.len(),
        pages_per_host_page,
        "OS PAGEMAP_SCAN must report EXACTLY {pages_per_host_page} dirty 4 KiB pages (= 1 host page)"
    );
    for (k, slice) in val_dirty.iter().enumerate() {
        assert_eq!(slice.chunk_idx, 1);
        assert_eq!(
            slice.page_offset,
            target_host_page_off + k * SNAPSHOT_PAGE_SIZE
        );
    }

    let delta1 = clone1.dump_dirty_delta().unwrap();

    // 3. Restore clone2 from real `MAP_PRIVATE` base + delta1, mutate chunk 2
    //    slot 5 (page 0 of `val`), dump delta2, restore clone3 from base + [delta1, delta2]!
    let mut clone2: Table<Dentry> = Table::new(Arc::clone(&domain), cfg);
    let c2_lock = clone2
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let c2_val = clone2
        .add_named_guarded_column::<u64>("val", c2_lock.domain())
        .unwrap();
    let c2_name = clone2
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    clone2
        .restore_mapped_base(source_id, &base_layout, &[&delta1])
        .unwrap();

    // Chunk 0 & chunk 2 MUST still have 0 OS dirty pages on clone2!
    let c2_dirty = c2_val.dirty_pages_for_snapshot().unwrap();
    assert_eq!(c2_dirty.len(), pages_per_host_page);
    for (k, slice) in c2_dirty.iter().enumerate() {
        assert_eq!(
            (slice.chunk_idx, slice.page_offset),
            (1, target_host_page_off + k * SNAPSHOT_PAGE_SIZE)
        );
    }
    assert!(clone2.header_dirty_pages_for_snapshot().unwrap().is_empty());
    assert!(c2_name.dirty_pages_for_snapshot().unwrap().is_empty());

    let target_idx2 = 2048 + 5;
    {
        let mut wg = c2_lock.write(&clone2, handles[target_idx2]).unwrap();
        *wg.write(&c2_val) = 0x7777_8888_9999_AAAA;
    }
    let delta2 = clone2.dump_dirty_delta().unwrap();

    let mut clone3: Table<Dentry> = Table::new(Arc::clone(&domain), cfg);
    let c3_lock = clone3
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let c3_val = clone3
        .add_named_guarded_column::<u64>("val", c3_lock.domain())
        .unwrap();
    let c3_name = clone3
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    clone3
        .restore_mapped_base(source_id, &base_layout, &[&delta1, &delta2])
        .unwrap();

    assert_eq!(
        *c3_lock
            .read(&clone3, handles[target_idx])
            .unwrap()
            .read(&c3_val),
        0x5555_AAAA_1234_5678
    );
    assert_eq!(
        *c3_lock
            .read(&clone3, handles[target_idx2])
            .unwrap()
            .read(&c3_val),
        0x7777_8888_9999_AAAA
    );
    assert_eq!(
        *c3_lock.read(&clone3, handles[0]).unwrap().read(&c3_val),
        0xF00D_0000
    );
    assert_eq!(
        c3_name
            .get(&thread.pin(), &clone3, handles[3071])
            .unwrap()
            .hash,
        3071 * 29 + 3
    );
    assert_eq!(clone3.dump_full().unwrap(), clone2.dump_full().unwrap());

    // 4. Stress the Linux 6.18 `PAGEMAP_SCAN` `vec_len <= 512` hazard!
    //    Create a single large chunk with >1200 4 KiB pages (1024 slots * 4096 B
    //    or 16384 slots * 512 B = 8 MiB = 2048 pages), map it `MAP_PRIVATE`,
    //    dirty EVERY OTHER page (= 1024 non-contiguous dirty regions, > 512!),
    //    and verify `dirty_pages_for_snapshot()` reports EXACTLY 1024 pages with
    //    ZERO duplicates and ZERO missed pages!
    let big_cfg = TableConfig {
        chunk_shift: 14, // 16384 slots/chunk
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let big_base: Table<Task> = Table::new(Arc::clone(&domain), big_cfg);
    let big_col = big_base
        .add_named_atomic_column::<[AtomicU64; 64]>("slab512") // 512 B/slot -> 8 MiB = 2048 pages!
        .unwrap();
    let mut big_handles = Vec::with_capacity(16384);
    for i in 0..16384u64 {
        let d = big_base.alloc_draft(&thread).unwrap();
        big_col.init(&d, |arr| arr[0].store(i + 1, Ordering::Relaxed));
        big_handles.push(d.publish());
    }
    big_base.flush_for_snapshot(&mut thread);
    let big_bytes = big_base.dump_full().unwrap();
    let big_layout = parse_base_layout(&big_bytes).unwrap();
    let big_src = host
        .linux
        .register_temp_file(&tmp, "big_table.rvtb", &big_bytes);

    let mut big_clone: Table<Task> = Table::new(Arc::clone(&domain), big_cfg);
    let big_clone_col = big_clone
        .add_named_atomic_column::<[AtomicU64; 64]>("slab512")
        .unwrap();
    big_clone
        .restore_mapped_base(big_src, &big_layout, &[])
        .unwrap();

    // Compute counts from `host_ps` (supports 4 KiB, 16 KiB, and 64 KiB Linux
    // kernels cleanly without hardcoding 4 KiB assumptions!).
    // On 4 KiB kernels: 2048 host pages -> touching every even host page yields
    // 1024 non-contiguous dirty regions (> 2x the Linux 6.18 `PAGEMAP_WALK_SIZE = 512` limit!).
    let total_bytes = 16384 * 512;
    let total_host_pages = total_bytes / host_ps;
    let slots_per_host_page = host_ps / 512;
    let expected_dirty_4k = (total_host_pages / 2) * pages_per_host_page;
    {
        let pin = thread.pin();
        for hp in (0..total_host_pages).step_by(2) {
            let h = big_handles[hp * slots_per_host_page];
            big_clone_col.get(&pin, &big_clone, h).unwrap()[0]
                .store(0x9000_0000 + hp as u64, Ordering::Relaxed);
        }
    }

    let big_dirty = big_clone_col.dirty_pages_for_snapshot().unwrap();
    assert_eq!(
        big_dirty.len(),
        expected_dirty_4k,
        "PAGEMAP_SCAN with vec_len <= 512 must report exact {expected_dirty_4k} dirty 4 KiB pages"
    );
    let mut expected_offsets = Vec::with_capacity(expected_dirty_4k);
    for hp in (0..total_host_pages).step_by(2) {
        let base_off = hp * host_ps;
        for sub in 0..pages_per_host_page {
            expected_offsets.push(base_off + sub * SNAPSHOT_PAGE_SIZE);
        }
    }
    for (slice, expected_off) in big_dirty.iter().zip(&expected_offsets) {
        assert_eq!(slice.chunk_idx, 0);
        assert_eq!(slice.page_offset, *expected_off);
    }

    // Confirm real `PAGEMAP_SCAN` ioctl actually executed on Linux >= 6.7,
    // and `/proc/self/pagemap` pread fallback ran on older kernels (e.g. 6.1/6.6).
    let kernel_ge_6_7 = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .and_then(|s| {
            let mut parts = s.trim().split('.');
            let major: u32 = parts.next()?.parse().ok()?;
            let minor_str = parts.next()?;
            let minor: u32 = minor_str
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .ok()?;
            Some((major, minor) >= (6, 7))
        })
        .unwrap_or(false);
    if kernel_ge_6_7 {
        assert!(
            host.linux.pagemap_scan_calls() > scan_before,
            "expected Linux PAGEMAP_SCAN ioctl to run on kernel >= 6.7"
        );
    } else {
        assert!(
            host.linux.pread_fallback_calls() > pread_before,
            "expected Linux /proc/self/pagemap pread fallback to run on kernel < 6.7"
        );
    }

    // 5. Real Linux MAP_PRIVATE base-bytes hazard test:
    //    Base chunk has slot 0 live and slot 1 free with stale non-zero bytes
    //    in the base file; restoring via MAP_PRIVATE and allocating slot 1 must
    //    explicitly initialize slot 1 to zero (never exposing stale base bytes).
    let hz_cfg = TableConfig {
        chunk_shift: 4,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let hz_base: Table<Task> = Table::new(Arc::clone(&domain), hz_cfg);
    let hz_lock = hz_base
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let hz_val = hz_base
        .add_named_guarded_column::<u64>("val", hz_lock.domain())
        .unwrap();
    let mut hd0 = hz_base.alloc_draft(&thread).unwrap();
    hz_val.init(&mut hd0, 0xAAAA_AAAA);
    let hh0 = hd0.publish();
    let mut hd1 = hz_base.alloc_draft(&thread).unwrap();
    hz_val.init(&mut hd1, 0xDEAD_BEEF_CAFE_BABE);
    let hh1 = hd1.publish();
    // Free slot 1 -> chunk 0 stays Present (slot 0 live), stale 0xDEAD_BEEF... remains in file!
    assert!(hz_base.free(&thread, hh1));
    hz_base.flush_for_snapshot(&mut thread);
    let hz_bytes = hz_base.dump_full().unwrap();
    let hz_layout = parse_base_layout(&hz_bytes).unwrap();
    let hz_src = host
        .linux
        .register_temp_file(&tmp, "hz_base.rvtb", &hz_bytes);

    let mut hz_clone: Table<Task> = Table::new(Arc::clone(&domain), hz_cfg);
    let hzc_lock = hz_clone
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let hzc_val = hz_clone
        .add_named_guarded_column::<u64>("val", hzc_lock.domain())
        .unwrap();
    hz_clone
        .restore_mapped_base(hz_src, &hz_layout, &[])
        .unwrap();
    assert!(hz_clone.is_live(hh0));
    assert!(!hz_clone.is_live(hh1));
    // Allocate a new row -> recycles slot 1 -> MUST read 0, never 0xDEAD_BEEF_CAFE_BABE!
    let hh1_new = hz_clone.alloc(&thread).unwrap();
    assert_eq!(hh1_new.index, hh1.index);
    assert_eq!(hh1_new.generation, 3);
    assert_eq!(
        *hzc_lock.read(&hz_clone, hh1_new).unwrap().read(&hzc_val),
        0
    );

    host.linux.unregister_source(source_id);
    host.linux.unregister_source(big_src);
    host.linux.unregister_source(hz_src);
}
