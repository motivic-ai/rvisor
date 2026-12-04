//! Package S2 persistence audit tests: direct-map sealing, panic rollback, and snapshot locks.

mod persistence_common;

use core::sync::atomic::{AtomicUsize, Ordering};
use persistence_common::{AtomicCounters, MockPersistHost, resign_snapshot_digest, router_host};
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::{Dentry, Task, WaitEntry, WaitQueue};
use rvisor_kernel_table::{
    AdditiveZeroUpgrade, AtomicRow, ColumnDescriptor, ColumnUpgradePlan, GlobalLock, ListHead,
    ListLinks, OwnershipState, OwnershipWord, PersistError, Plain, QuiescenceDomain, SeqLock,
    ShardedLock, SourceRowView, Table, TableConfig, TableSchemaDescriptor, TableSchemaUpgrade,
    TableSet, parse_base_layout,
};
use std::sync::Arc;

/// Custom `Plain` impl containing a `bool` with non-pow2 stride (3 bytes ->
/// straddles 4 KiB page boundaries). Inherits default `DIRECT_MAP_COMPATIBLE == false`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
struct CustomBoolRow {
    active: bool,
    tag: u16,
}

impl Plain for CustomBoolRow {
    const PLAIN_SIZE: usize = 3;

    fn zeroed() -> Self {
        Self {
            active: false,
            tag: 0,
        }
    }

    fn write_plain(&self, dst: &mut [u8]) {
        dst[0] = u8::from(self.active);
        dst[1..3].copy_from_slice(&self.tag.to_le_bytes());
    }

    fn read_plain(src: &[u8]) -> Self {
        Self {
            active: src[0] != 0,
            tag: u16::from_le_bytes([src[1], src[2]]),
        }
    }
}

/// Adversarial external `Plain` impl containing a `bool` that attempts to
/// override `DIRECT_MAP_COMPATIBLE = true` without holding the crate seal.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
struct ForgedDirectMapBool {
    flag: bool,
    code: u8,
    extra: u8,
}

impl Plain for ForgedDirectMapBool {
    const PLAIN_SIZE: usize = 3;
    const DIRECT_MAP_COMPATIBLE: bool = true;

    fn zeroed() -> Self {
        Self {
            flag: false,
            code: 0,
            extra: 0,
        }
    }

    fn write_plain(&self, dst: &mut [u8]) {
        dst[0] = u8::from(self.flag);
        dst[1] = self.code;
        dst[2] = self.extra;
    }

    fn read_plain(src: &[u8]) -> Self {
        Self {
            flag: src[0] != 0,
            code: src[1],
            extra: src[2],
        }
    }
}

#[test]
fn s2_audit_1_and_8_sealed_direct_map_custom_bool_seqlock_and_ownership_validation() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    // 1. Default `Plain::DIRECT_MAP_COMPATIBLE` is `false` for manual impls;
    //    `SeqLock`, `AtomicCounters` (embedding `SeqLock`), and `OwnershipWord`
    //    all have `DIRECT_MAP_COMPATIBLE == false`.
    const {
        assert!(!CustomBoolRow::DIRECT_MAP_COMPATIBLE);
        assert!(!SeqLock::DIRECT_MAP_COMPATIBLE);
        assert!(!AtomicCounters::DIRECT_MAP_COMPATIBLE);
        assert!(!OwnershipWord::DIRECT_MAP_COMPATIBLE);
    }

    // 2. Round-trip BOTH `CustomBoolRow` AND adversarial `ForgedDirectMapBool`
    //    (which tried to set `DIRECT_MAP_COMPATIBLE = true`!).
    //    Use `chunk_shift = 11` (2048 slots * 3 B = 6144 B -> straddles 4 KiB
    //    boundary!) to exercise `overlay_chunk_page_bytes` non-direct-map path!
    let cfg = TableConfig {
        chunk_shift: 11,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let src: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let src_lock = src
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let src_bool = src
        .add_named_guarded_column::<CustomBoolRow>("custom_bool", src_lock.domain())
        .unwrap();
    let src_forged = src
        .add_named_guarded_column::<ForgedDirectMapBool>("forged_bool", src_lock.domain())
        .unwrap();

    assert!(
        !src_bool.descriptor().direct_map_compatible,
        "custom Plain impl MUST have direct_map_compatible == false"
    );
    assert!(
        !src_forged.descriptor().direct_map_compatible,
        "sealed __DIRECT_MAP_SEAL MUST prevent safe override to direct_map_compatible == true"
    );

    let mut handles = Vec::new();
    for i in 0..1400u16 {
        let mut d = src.alloc_draft(&thread).unwrap();
        src_bool.init(
            &mut d,
            CustomBoolRow {
                active: (i % 3) == 0,
                tag: i.wrapping_mul(17) ^ 0x5A5A,
            },
        );
        src_forged.init(
            &mut d,
            ForgedDirectMapBool {
                flag: (i % 2) == 0,
                code: (i & 0xFF) as u8,
                extra: ((i >> 8) & 0xFF) as u8,
            },
        );
        handles.push(d.publish());
    }
    src.flush_for_snapshot(&mut thread);

    let base_bytes = src.dump_full().unwrap();
    let base_layout = parse_base_layout(&base_bytes).unwrap();
    let base_src = host.mock.register_source(base_bytes.clone());

    // `restore_mapped_base` MUST reject custom / forged Plain columns!
    let mut mapped_dst: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let md_lock = mapped_dst
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let _ = mapped_dst
        .add_named_guarded_column::<CustomBoolRow>("custom_bool", md_lock.domain())
        .unwrap();
    let _ = mapped_dst
        .add_named_guarded_column::<ForgedDirectMapBool>("forged_bool", md_lock.domain())
        .unwrap();
    let err = mapped_dst
        .restore_mapped_base(base_src, &base_layout, &[])
        .unwrap_err();
    assert_eq!(
        err,
        PersistError::ColumnNotDirectMappable {
            column_name: "custom_bool".to_owned()
        }
    );

    // Mutate straddling slot 1365 (`1365 * 3 = 4095`, straddles 4096 boundary!)
    // and dump a delta; craft non-boolean raw byte `0xFF` in the delta to prove
    // `overlay_chunk_page_bytes` goes through `read_plain` (normalizing `0xFF -> true`)
    // instead of raw `memcpy` into `UnsafeCell<bool>`!
    let mut regions = Vec::new();
    if let Some(r) = src.header_chunk_region(0) {
        regions.push(r.id);
    }
    if let Some(r) = src_bool.chunk_region(0) {
        regions.push(r.id);
    }
    if let Some(r) = src_forged.chunk_region(0) {
        regions.push(r.id);
    }
    host.mock.reset_dirty_baselines(&regions);
    src.mark_delta_baseline(base_layout.info.image_digest);

    {
        let mut wg = src_lock.write(&src, handles[1365]).unwrap();
        *wg.write(&src_bool) = CustomBoolRow {
            active: true,
            tag: 0xBEEF,
        };
        *wg.write(&src_forged) = ForgedDirectMapBool {
            flag: true,
            code: 0xAB,
            extra: 0xCD,
        };
    }
    let mut delta_bytes = src.dump_dirty_delta().unwrap();
    // Replace slot 1365's `flag` byte (`0x01`) inside `forged_bool`'s page 0
    // delta (`offset 4095`, straddling the 4096-byte boundary!) with raw `0xFF`
    // (an invalid `bool` bit pattern!) and re-sign: proves `overlay_chunk_page_bytes`
    // goes through `ForgedDirectMapBool::read_plain` (normalizing `0xFF -> true`)
    // instead of raw `memcpy` into `UnsafeCell<bool>`!
    // Locate the 4 KiB page for `forged_bool` page 0 (last byte == 1 at offset 4095,
    // preceding 3 bytes are slot 1364 = `(flag=true (1), code=(1364 & 0xFF)=0x54, extra=(1364 >> 8)=0x05)`):
    let slot1364_and_1365_flag = [1u8, (1364u16 & 0xFF) as u8, (1364u16 >> 8) as u8, 1u8];
    let pat_pos = delta_bytes
        .windows(4)
        .position(|w| w == slot1364_and_1365_flag)
        .expect("locate straddling slot 1365 flag byte in forged_bool delta page 0");
    delta_bytes[pat_pos + 3] = 0xFF;
    resign_snapshot_digest(&mut delta_bytes);

    // Full restore + delta overlay MUST round-trip every row including straddling slot 1365!
    let mut dst: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let dst_lock = dst
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let dst_bool = dst
        .add_named_guarded_column::<CustomBoolRow>("custom_bool", dst_lock.domain())
        .unwrap();
    let dst_forged = dst
        .add_named_guarded_column::<ForgedDirectMapBool>("forged_bool", dst_lock.domain())
        .unwrap();
    dst.restore_full_with_deltas(&base_bytes, &[&delta_bytes])
        .unwrap();

    let b1365 = *dst_lock.read(&dst, handles[1365]).unwrap().read(&dst_bool);
    assert_eq!(
        b1365,
        CustomBoolRow {
            active: true,
            tag: 0xBEEF
        }
    );
    let f1365 = *dst_lock
        .read(&dst, handles[1365])
        .unwrap()
        .read(&dst_forged);
    assert_eq!(
        f1365,
        ForgedDirectMapBool {
            flag: true,
            code: 0xAB,
            extra: 0xCD
        }
    );
    assert_eq!(
        *dst_lock.read(&dst, handles[10]).unwrap().read(&dst_bool),
        CustomBoolRow {
            active: false,
            tag: 10u16.wrapping_mul(17) ^ 0x5A5A,
        }
    );

    // 3. SeqLock odd-bit sanitization AND OwnershipWord invalid-state (`> 3`) rejection!
    let small_cfg = TableConfig {
        chunk_shift: 4,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let s_src: Table<Task> = Table::new(Arc::clone(&domain), small_cfg);
    let s_seq = s_src.add_named_atomic_column::<SeqLock>("seqlock").unwrap();
    let s_own = s_src.add_named_ownership_column("own").unwrap();
    let sh = s_src.alloc(&thread).unwrap();
    let _ = &s_seq;
    let _ = &s_own;
    s_src.flush_for_snapshot(&mut thread);

    let clean_bytes = s_src.dump_full().unwrap();
    let clean_layout = parse_base_layout(&clean_bytes).unwrap();
    let (seq_off, _) = clean_layout.chunks[0].column_offsets[0];
    let (own_off, _) = clean_layout.chunks[0].column_offsets[1];

    // (a) Corrupt SeqLock slot 0 to odd value `7` -> `restore_full` MUST sanitize
    //     to even `6` so `try_read_begin()` succeeds immediately without spinning!
    let mut odd_seq_bytes = clean_bytes.clone();
    odd_seq_bytes[seq_off as usize..seq_off as usize + 4].copy_from_slice(&7u32.to_le_bytes());
    resign_snapshot_digest(&mut odd_seq_bytes);

    let mut s_dst: Table<Task> = Table::new(Arc::clone(&domain), small_cfg);
    let d_seq = s_dst.add_named_atomic_column::<SeqLock>("seqlock").unwrap();
    let _ = s_dst.add_named_ownership_column("own").unwrap();
    s_dst.restore_full(&odd_seq_bytes).unwrap();
    {
        let pin = thread.pin();
        let restored_seq = d_seq.get(&pin, &s_dst, sh).unwrap();
        assert_eq!(
            restored_seq.raw(),
            6,
            "odd SeqLock MUST be sanitized (& !1) on restore"
        );
        assert!(restored_seq.try_read_begin().is_some());
    }

    // (b) Corrupt OwnershipWord slot 0 to `99` (`> 3`) -> `restore_full` MUST
    //     return `Err(PersistError::CorruptImage(_))` cleanly without panicking!
    let mut bad_own_bytes = clean_bytes.clone();
    bad_own_bytes[own_off as usize..own_off as usize + 4].copy_from_slice(&99u32.to_le_bytes());
    resign_snapshot_digest(&mut bad_own_bytes);

    let mut s_dst_bad: Table<Task> = Table::new(Arc::clone(&domain), small_cfg);
    let _ = s_dst_bad
        .add_named_atomic_column::<SeqLock>("seqlock")
        .unwrap();
    let _ = s_dst_bad.add_named_ownership_column("own").unwrap();
    let err = s_dst_bad.restore_full(&bad_own_bytes).unwrap_err();
    assert!(matches!(err, PersistError::CorruptImage(_)));
    assert_eq!(s_dst_bad.stats().header_bytes, 0);
    assert_eq!(s_dst_bad.stats().column_bytes, 0);
}

#[test]
fn s2_audit_2_4_9_panic_rollback_and_overflow_radix_region_cleanup() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    // 20 chunks (`chunk_shift = 2` -> 4 slots/chunk) so chunks 16..20 allocate
    // overflow radix L1 and L2 nodes!
    let cfg = TableConfig {
        chunk_shift: 2,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let src: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    let src_v = src.add_named_frozen_column::<u64>("v").unwrap();
    for i in 0..80u64 {
        let mut d = src.alloc_draft(&thread).unwrap();
        src_v.init(&mut d, i + 1);
        let _ = d.publish();
    }
    src.flush_for_snapshot(&mut thread);
    let full_bytes = src.dump_full().unwrap();
    let layout = parse_base_layout(&full_bytes).unwrap();
    let src_id = host.mock.register_source(full_bytes.clone());

    struct PanicOnChunk18Upgrade;
    impl TableSchemaUpgrade for PanicOnChunk18Upgrade {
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
            if source_row.row_index() >= 72 {
                panic!("intentional panic inside transform_row on overflow chunk 18");
            }
            let raw = source_row.column_bytes(0).unwrap();
            dst.copy_from_slice(raw);
            Ok(())
        }
    }

    // 1. Panic inside `transform_row` during BOTH `restore_mapped_base_with_upgrade`
    //    AND `restore_full_with_upgrade` after overflow radix chunks (>= 16) were attached!
    for mapped in [true, false] {
        let mut dst: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 2);
        let _dst_v = dst.add_named_frozen_column::<u64>("v").unwrap();

        let regions_before = MockPersistHost::thread_live_region_balance();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if mapped {
                let _ = dst.restore_mapped_base_with_upgrade(
                    src_id,
                    &layout,
                    &[],
                    &PanicOnChunk18Upgrade,
                );
            } else {
                let _ = dst.restore_full_with_upgrade(&full_bytes, &[], &PanicOnChunk18Upgrade);
            }
        }));
        assert!(caught.is_err(), "expected panic inside transform_row");

        // RAII rollback guard MUST release ALL data chunks, temporary mapped
        // regions, AND overflow radix L1/L2 regions!
        assert_eq!(dst.stats().present_chunks, 0);
        assert_eq!(
            dst.stats().header_bytes,
            0,
            "overflow radix L1/L2 Header regions MUST be released on rollback"
        );
        assert_eq!(
            dst.stats().column_bytes,
            0,
            "overflow radix L1/L2 column regions MUST be released on rollback"
        );
        assert_eq!(
            MockPersistHost::thread_live_region_balance(),
            regions_before,
            "zero HostRegions may leak after panic during restore (mapped={mapped})"
        );

        // And the same table MUST remain unpoisoned and usable for a clean restore!
        dst.restore_full_with_upgrade(&full_bytes, &[], &AdditiveZeroUpgrade::new())
            .unwrap();
        assert_eq!(dst.stats().present_chunks, 20);
        assert_eq!(dst.stats().live_rows, 80);
    }

    // 2. Panic inside `Plain::read_plain` (inside `ChunkedArray::ensure_chunk_with`
    //    while `ChunkedArray::regions` mutex is locked!): MUST NOT leak the
    //    newly allocated `HostRegion` AND MUST NOT double-panic abort on Drop!
    static PANIC_ON_READ: AtomicUsize = AtomicUsize::new(0);

    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct PanickingPlain(u64);
    impl Plain for PanickingPlain {
        const PLAIN_SIZE: usize = 8;
        fn zeroed() -> Self {
            Self(0)
        }
        fn write_plain(&self, dst: &mut [u8]) {
            self.0.write_plain(dst);
        }
        fn read_plain(src: &[u8]) -> Self {
            let v = u64::read_plain(src);
            if PANIC_ON_READ.load(Ordering::Relaxed) != 0 && v == 77 {
                panic!("intentional panic inside Plain::read_plain");
            }
            Self(v)
        }
    }

    let p_src: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let p_col = p_src
        .add_named_frozen_column::<PanickingPlain>("p")
        .unwrap();
    for i in 0..80u64 {
        let mut d = p_src.alloc_draft(&thread).unwrap();
        p_col.init(&mut d, PanickingPlain(i));
        let _ = d.publish();
    }
    p_src.flush_for_snapshot(&mut thread);
    let p_bytes = p_src.dump_full().unwrap();

    let mut p_dst: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let _p_dst_col = p_dst
        .add_named_frozen_column::<PanickingPlain>("p")
        .unwrap();
    let regions_before = MockPersistHost::thread_live_region_balance();
    PANIC_ON_READ.store(1, Ordering::Relaxed);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = p_dst.restore_full(&p_bytes);
    }));
    PANIC_ON_READ.store(0, Ordering::Relaxed);
    assert!(caught.is_err());
    assert_eq!(p_dst.stats().present_chunks, 0);
    assert_eq!(p_dst.stats().header_bytes, 0);
    assert_eq!(p_dst.stats().column_bytes, 0);
    assert_eq!(
        MockPersistHost::thread_live_region_balance(),
        regions_before,
        "RegionGuard + rollback MUST release every region on read_plain panic"
    );
    // Clean subsequent restore succeeds even after `ChunkedArray::regions` was
    // poisoned during `init_slot`!
    p_dst.restore_full(&p_bytes).unwrap();
    assert_eq!(p_dst.stats().live_rows, 80);
}

#[test]
fn s2_audit_3_sound_snapshot_locks_and_private_quiescence_checks() {
    let _host = router_host();
    let regions_before = MockPersistHost::thread_live_region_balance();
    {
        let domain = QuiescenceDomain::new();
        let mut thread = domain.register();
        let set = TableSet::new(Arc::clone(&domain));

        let cfg = TableConfig {
            chunk_shift: 4,
            initial_generation: 0,
            magazine_shards: 1,
            release_empty_chunks: true,
        };

        // Container table (`WaitQueue`)
        let q_tbl: Table<WaitQueue> = set.create_table(cfg);
        let q_lock = q_tbl
            .add_named_lock_column("q_lock", LockLevel::WaitQueue)
            .unwrap();
        let q_head = q_tbl
            .add_named_guarded_column::<ListHead<WaitEntry>>("q_head", q_lock.domain())
            .unwrap();
        let qh = q_tbl.alloc(&thread).unwrap();

        // GlobalLock + ShardedLock
        let glob_lock = GlobalLock::new(LockLevel::ProcessTree);
        let shard_lock = ShardedLock::new(LockLevel::FutexBucket, 16);

        // Table with EVERY guarded / private / frozen kind!
        let tbl: Table<WaitEntry> = set.create_table(cfg);
        let row_lock = tbl
            .add_named_lock_column("row_lock", LockLevel::SignalHandlers)
            .unwrap();
        let unguarded_lock = tbl
            .add_named_lock_column("unguarded_lock", LockLevel::DentryRow)
            .unwrap();
        let g_row = tbl
            .add_named_guarded_column::<u64>("g_row", row_lock.domain())
            .unwrap();
        let g_glob = tbl
            .add_named_guarded_column::<u64>("g_glob", glob_lock.domain())
            .unwrap();
        let g_shard = tbl
            .add_named_guarded_column::<u64>("g_shard", shard_lock.domain())
            .unwrap();
        let owner_col = tbl.add_named_owner_column("owner", &q_lock).unwrap();
        let cg_links = tbl
            .add_named_container_guarded_column::<WaitQueue, ListLinks<WaitEntry>>(
                "cg_links", &q_lock,
            )
            .unwrap();
        let dual_col = tbl
            .add_named_dual_guarded_column::<u64>("dual", glob_lock.domain(), row_lock.domain())
            .unwrap();
        let own_col = tbl.add_named_ownership_column("own").unwrap();
        let priv_col = tbl.add_named_private_column::<u64>("priv").unwrap();
        let frozen_col = tbl.add_named_frozen_column::<u64>("frozen").unwrap();

        let mut d = tbl.alloc_draft(&thread).unwrap();
        g_row.init(&mut d, 11);
        g_glob.init(&mut d, 22);
        g_shard.init(&mut d, 33);
        dual_col.init(&mut d, 44);
        priv_col.init(&mut d, 55);
        frozen_col.init(&mut d, 66);
        let h0 = d.publish();

        // Link `h0` into container `qh`.
        {
            let mut qg = q_lock.write(&q_tbl, qh).unwrap();
            let mut head = *qg.read(&q_head);
            head.push_back_container(&mut qg, &owner_col, &tbl, &cg_links, h0);
            *qg.write(&q_head) = head;
        }
        tbl.flush_for_snapshot(&mut thread);

        // Baseline clean dump succeeds!
        let baseline = tbl.dump_full().unwrap();

        // 1. Holding write guard on an UNGUARDED `LockColumn` MUST still succeed!
        {
            let _u = unguarded_lock.write(&tbl, h0).unwrap();
            assert_eq!(tbl.dump_full().unwrap(), baseline);
        }

        // 2. Holding `RowWriteGuard` on `row_lock` -> `g_row` returns `Busy`;
        //    holding `RowReadGuard` -> succeeds!
        {
            let _w = row_lock.write(&tbl, h0).unwrap();
            assert!(matches!(tbl.dump_full(), Err(PersistError::Busy(_))));
            assert!(matches!(tbl.dump_dirty_delta(), Err(PersistError::Busy(_))));
            assert!(matches!(
                tbl.dirty_pages_for_snapshot(),
                Err(PersistError::Busy(_))
            ));
        }
        {
            let _r = row_lock.read(&tbl, h0).unwrap();
            assert_eq!(tbl.dump_full().unwrap(), baseline);
        }

        // 3. Holding `GlobalWriteGuard` on `glob_lock` -> `g_glob` returns `Busy`;
        //    holding `GlobalReadGuard` -> succeeds!
        {
            let _w = glob_lock.write();
            assert!(matches!(tbl.dump_full(), Err(PersistError::Busy(_))));
        }
        {
            let _r = glob_lock.read();
            assert_eq!(tbl.dump_full().unwrap(), baseline);
        }

        // 4. Holding `ShardedWriteGuard` on `shard_lock` covering `h0` -> `Busy`;
        //    holding `ShardedReadGuard` -> succeeds!
        {
            let _w = shard_lock.write(h0.index);
            assert!(matches!(tbl.dump_full(), Err(PersistError::Busy(_))));
        }
        {
            let _r = shard_lock.read(h0.index);
            assert_eq!(tbl.dump_full().unwrap(), baseline);
        }

        // 5. Holding container's `RowWriteGuard` on `q_lock[qh]` -> `cg_links` returns `Busy`;
        //    holding container's `RowReadGuard` -> succeeds!
        {
            let _w = q_lock.write(&q_tbl, qh).unwrap();
            assert!(matches!(tbl.dump_full(), Err(PersistError::Busy(_))));
        }
        {
            let _r = q_lock.read(&q_tbl, qh).unwrap();
            assert_eq!(tbl.dump_full().unwrap(), baseline);
        }

        // 6. DualGuarded-only table: holding ONLY `lock_a` write guard succeeds
        //    (reads via `lock_b`), while holding BOTH `lock_a` AND `lock_b` write
        //    guards returns `Busy`!
        {
            let dt: Table<Task> = set.create_table(cfg);
            let dl_a = GlobalLock::new(LockLevel::ProcessTree);
            let dl_b = dt
                .add_named_lock_column("dl_b", LockLevel::ThreadGroupSignal)
                .unwrap();
            let dcol = dt
                .add_named_dual_guarded_column::<u64>("dcol", dl_a.domain(), dl_b.domain())
                .unwrap();
            let mut dd = dt.alloc_draft(&thread).unwrap();
            dcol.init(&mut dd, 999);
            let dh = dd.publish();
            dt.flush_for_snapshot(&mut thread);

            let d_base = dt.dump_full().unwrap();
            {
                let _wa = dl_a.write();
                assert_eq!(
                    dt.dump_full().unwrap(),
                    d_base,
                    "holding only lock_a on DualGuardedColumn still permits reading under lock_b"
                );
                let _wb = dl_b.write(&dt, dh).unwrap();
                assert!(
                    matches!(dt.dump_full(), Err(PersistError::Busy(_))),
                    "holding BOTH lock_a and lock_b on DualGuardedColumn MUST return Busy"
                );
            }
        }

        // 7. `PrivateColumn` + `OwnershipColumn`:
        //    - `Running` -> `Err(PersistError::NotQuiesced)`
        //    - `Parked` -> succeeds (temporarily claims `Parked -> Claimed -> Parked`)
        //    - `Claimed` -> `Err(PersistError::NotQuiesced)`
        let owner = own_col.bind_owner(&tbl, h0).unwrap();
        assert_eq!(tbl.dump_full().unwrap_err(), PersistError::NotQuiesced);
        assert_eq!(
            tbl.dirty_pages_for_snapshot().unwrap_err(),
            PersistError::NotQuiesced
        );
        let parked = owner.park(&own_col, &tbl);
        assert!(tbl.dump_full().is_ok());
        assert_eq!(own_col.state_of(&tbl, h0), Some(OwnershipState::Parked));
        {
            let _claim = own_col.try_claim(&tbl, h0).unwrap();
            assert_eq!(tbl.dump_full().unwrap_err(), PersistError::NotQuiesced);
        }
        let resumed = parked.resume(&own_col, &tbl);
        resumed.unbind(&own_col, &tbl);

        // 8. Active unpublished `DraftSlot` (holding `&mut T` via `FrozenColumn::init_mut`)
        //    concurrent with `dump_full`: even-generation slot is skipped cleanly -> ZERO UB!
        {
            let mut draft = tbl.alloc_draft(&thread).unwrap();
            let f_mut = frozen_col.init_mut(&mut draft);
            *f_mut = 0x1234_5678;
            assert!(tbl.dump_full().is_ok());
            assert_eq!(*f_mut, 0x1234_5678);
        }
    }

    // Teardown regression check: dropping tables owning OwnerColumn,
    // OwnershipColumn, LockColumn, Guarded/ContainerGuarded/DualGuarded/Private
    // columns MUST have zero Arc cycles and release every HostRegion!
    assert_eq!(
        MockPersistHost::thread_live_region_balance(),
        regions_before,
        "dropping tables with OwnerColumn/OwnershipColumn/all column kinds must leak zero HostRegions"
    );
}
