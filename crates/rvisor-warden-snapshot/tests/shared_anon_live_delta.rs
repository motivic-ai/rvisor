#![forbid(unsafe_code)]

//! Shared anonymous `MAP_SHARED` snapshot tests: stopped capture rollback and live incremental deltas.

mod shared_anon_common;

use core::sync::atomic::Ordering;
use rvisor_blob::{BlobStore, MemoryStore};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_arch::arm64::Arm64;
use rvisor_kernel_core::{Access, Prot};
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_protocol::HostArch;
use rvisor_warden_snapshot::{
    CaptureInput, CaptureOptions, RestoreOptions, SnapshotEngine, SnapshotError, SnapshotLineage,
};
use shared_anon_common::{
    CountingStore, PAGE_SIZE_U64, TestSandbox, capture_spaces, capture_spaces_stopped, ensure_host,
    fill_pattern_pages, job, read_bytes, restore_sandbox, teardown_sandbox, write_bytes,
};
use std::sync::Arc;

#[test]
fn stop_style_shared_anon_capture_restores_identically_and_rolls_back_on_commit_failure() {
    ensure_host();
    let counting = Arc::new(CountingStore::new());
    let store: Arc<dyn BlobStore> = counting.clone();

    let src = TestSandbox::new();
    let thread = src.quiescence.register();
    let as_a = src.mm.create_address_space(&thread).unwrap();
    let shared_va = 0x2000_0000u64;
    let num_pages = 8usize;
    let map_len = (num_pages as u64) * PAGE_SIZE_U64;
    let rw = Prot::READ.union(Prot::WRITE);

    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            map_len,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    let mut expected = vec![0u8; num_pages * PAGE_SIZE];
    for p in 0..num_pages {
        let mut page = [0u8; PAGE_SIZE];
        page[0] = (p as u8).wrapping_add(0x41);
        page[1..9].copy_from_slice(&(0x1000_u64 + p as u64).to_le_bytes());
        page[PAGE_SIZE - 1] = 0xEE ^ (p as u8);
        write_bytes(&src.mm, as_a, shared_va + (p as u64) * PAGE_SIZE_U64, &page);
        expected[p * PAGE_SIZE..(p + 1) * PAGE_SIZE].copy_from_slice(&page);
    }
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    // `prepare_snapshot_stw` must reject `world_stays_stopped_through_commit`.
    {
        let mut bad_opts = CaptureOptions::durable_full(job(900), HostArch::Arm64);
        bad_opts.world_stays_stopped_through_commit = true;
        let input = CaptureInput {
            quiescence: &src.quiescence,
            stw: &src.stw,
            tasks: &src.tasks,
            clock_rebase: Some(&src.clocks),
            mm: Some(&src.mm),
            address_spaces: &[(1, as_a), (2, as_b)],
            file_contents: &[],
            tables: &[],
            secrets_provider: None,
        };
        let err =
            SnapshotEngine::prepare_snapshot_stw(&input, bad_opts, &SnapshotLineage::new(), |_| {})
                .err()
                .expect("prepare_snapshot_stw must reject world_stays_stopped_through_commit");
        assert!(matches!(err, SnapshotError::InvalidArgument(_)));
    }

    // Compare `Stop`-style capture with the option set and without.
    let mut lineage_with = SnapshotLineage::new();
    let mut opts_with = CaptureOptions::durable_full(job(901), HostArch::Arm64);
    opts_with.world_stays_stopped_through_commit = true;
    let snap_with = capture_spaces_stopped(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        opts_with,
        &mut lineage_with,
    )
    .unwrap();

    let mut lineage_without = SnapshotLineage::new();
    let opts_without = CaptureOptions::durable_full(job(902), HostArch::Arm64);
    let snap_without = capture_spaces_stopped(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        opts_without,
        &mut lineage_without,
    )
    .unwrap();

    for (label, manifest_id) in [
        ("with_option", snap_with.manifest_id),
        ("without_option", snap_without.manifest_id),
    ] {
        let (dst, dst_thread, res) =
            restore_sandbox(&store, &manifest_id, RestoreOptions::resume(1));
        let ra = res.restored_spaces[0].1;
        let rb = res.restored_spaces[1].1;
        assert_eq!(
            read_bytes(&dst.mm, ra, shared_va, expected.len()),
            expected,
            "{label} as_a"
        );
        assert_eq!(
            read_bytes(&dst.mm, rb, shared_va, expected.len()),
            expected,
            "{label} as_b"
        );
        // Verify sharing is preserved between both restored address spaces.
        write_bytes(&dst.mm, rb, shared_va + PAGE_SIZE_U64, b"ping-shared");
        assert_eq!(
            read_bytes(&dst.mm, ra, shared_va + PAGE_SIZE_U64, 11),
            b"ping-shared",
            "{label} sharing"
        );
        teardown_sandbox(dst, &dst_thread, &[rb, ra], &[]);
    }

    // Mutate page 3 from as_b, then fail commit with `world_stays_stopped_through_commit = true`.
    let page3_va = shared_va + 3 * PAGE_SIZE_U64;
    let mut updated_page3 = [0u8; PAGE_SIZE];
    updated_page3[..12].copy_from_slice(b"after-fail-3");
    write_bytes(&src.mm, as_b, page3_va, &updated_page3);

    let runs_before = src
        .mm
        .resident_runs_in_range(as_a, shared_va, shared_va + map_len)
        .unwrap();
    let shared_slice = runs_before[0].1;
    let refcount_before = src
        .pool
        .page_refcount(shared_slice.extent, shared_slice.start_page + 3);
    let live_frames_before = src.pool.live_frames();
    assert!(
        src.pool
            .is_page_dirty(shared_slice.extent, shared_slice.start_page + 3)
    );

    counting.reset_counts();
    counting.fail_put_on.store(1, Ordering::Relaxed);
    let mut fail_opts = CaptureOptions::durable_delta(job(903), HostArch::Arm64);
    fail_opts.world_stays_stopped_through_commit = true;
    let err = capture_spaces_stopped(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        fail_opts,
        &mut lineage_with,
    )
    .expect_err("commit must fail on store put error");
    assert!(matches!(err, SnapshotError::Blob(_)));

    assert_eq!(
        src.pool.live_frames(),
        live_frames_before,
        "live_frames must be unchanged after failed commit"
    );
    assert_eq!(
        src.pool
            .page_refcount(shared_slice.extent, shared_slice.start_page + 3),
        refcount_before,
        "extent page refcount must be unchanged after failed commit"
    );
    assert!(
        src.pool
            .is_page_dirty(shared_slice.extent, shared_slice.start_page + 3),
        "dirty bit must be restored after failed commit"
    );

    // Next delta capture must still see the dirty page and persist updated_page3.
    counting.reset_counts();
    let mut retry_opts = CaptureOptions::durable_delta(job(904), HostArch::Arm64);
    retry_opts.world_stays_stopped_through_commit = true;
    let retry_snap = capture_spaces_stopped(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        retry_opts,
        &mut lineage_with,
    )
    .unwrap();

    let (dst, dst_thread, res) =
        restore_sandbox(&store, &retry_snap.manifest_id, RestoreOptions::resume(1));
    let ra = res.restored_spaces[0].1;
    let rb = res.restored_spaces[1].1;
    expected[3 * PAGE_SIZE..4 * PAGE_SIZE].copy_from_slice(&updated_page3);
    assert_eq!(read_bytes(&dst.mm, ra, shared_va, expected.len()), expected);
    assert_eq!(read_bytes(&dst.mm, rb, shared_va, expected.len()), expected);

    teardown_sandbox(dst, &dst_thread, &[rb, ra], &[]);
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

#[test]
fn live_delta_shared_anon_copies_and_writes_only_changed_pages() {
    ensure_host();
    let counting = Arc::new(CountingStore::new());
    let store: Arc<dyn BlobStore> = counting.clone();

    let src = TestSandbox::new();
    let thread = src.quiescence.register();
    let as_a = src.mm.create_address_space(&thread).unwrap();
    let shared_va = 0x2100_0000u64;
    let num_pages = 64usize;
    let map_len = (num_pages as u64) * PAGE_SIZE_U64;
    let rw = Prot::READ.union(Prot::WRITE);

    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            map_len,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    let mut expected = fill_pattern_pages(num_pages, 0x31);
    for p in 0..num_pages {
        write_bytes(
            &src.mm,
            as_a,
            shared_va + (p as u64) * PAGE_SIZE_U64,
            &expected[p * PAGE_SIZE..(p + 1) * PAGE_SIZE],
        );
    }
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let _full = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(910), HostArch::Arm64),
        &mut lineage,
    );

    // 1. Delta with nothing written reads and writes no page payload.
    counting.reset_counts();
    let empty_delta = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_delta(job(911), HostArch::Arm64),
        &mut lineage,
    );
    assert_eq!(empty_delta.stats.clean_pages_reused, num_pages as u64);
    assert_eq!(empty_delta.stats.dirty_pages_scanned, 0);
    assert_eq!(empty_delta.stats.memory_data_bytes_written, 0);
    assert_eq!(counting.bytes_read(), 0);
    assert!(
        counting.bytes_written() < PAGE_SIZE_U64,
        "empty delta wrote {} B (expected manifest/tree metadata only)",
        counting.bytes_written()
    );

    // 2. Write one page from the second address space (as_b).
    let mut page17 = [0u8; PAGE_SIZE];
    page17[0] = 0x99;
    page17[1..17].copy_from_slice(b"written-by-as-b!");
    write_bytes(&src.mm, as_b, shared_va + 17 * PAGE_SIZE_U64, &page17);
    expected[17 * PAGE_SIZE..18 * PAGE_SIZE].copy_from_slice(&page17);

    counting.reset_counts();
    let delta_as_b = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_delta(job(912), HostArch::Arm64),
        &mut lineage,
    );
    assert_eq!(delta_as_b.stats.clean_pages_reused, (num_pages - 1) as u64);
    assert_eq!(delta_as_b.stats.dirty_pages_scanned, 1);
    assert_eq!(delta_as_b.stats.memory_data_bytes_written, PAGE_SIZE_U64);
    assert!(
        counting.bytes_read() <= 2 * PAGE_SIZE_U64,
        "one-page delta read {} B (expected proportional to 1 page)",
        counting.bytes_read()
    );
    assert!(
        counting.bytes_written() <= 4 * PAGE_SIZE_U64,
        "one-page delta wrote {} B (expected proportional to 1 page)",
        counting.bytes_written()
    );

    let (dst, dst_thread, res) =
        restore_sandbox(&store, &delta_as_b.manifest_id, RestoreOptions::resume(1));
    let ra = res.restored_spaces[0].1;
    let rb = res.restored_spaces[1].1;
    assert_eq!(read_bytes(&dst.mm, ra, shared_va, expected.len()), expected);
    assert_eq!(read_bytes(&dst.mm, rb, shared_va, expected.len()), expected);
    teardown_sandbox(dst, &dst_thread, &[rb, ra], &[]);

    // 3. Write one page directly through `ExtentPool::copy_to_guest`.
    let page42_va = shared_va + 42 * PAGE_SIZE_U64;
    let runs = src
        .mm
        .resident_runs_in_range(as_a, page42_va, page42_va + PAGE_SIZE_U64)
        .unwrap();
    let slice = runs[0].1;
    let mut page42 = [0u8; PAGE_SIZE];
    page42[0] = 0xA4;
    page42[1..18].copy_from_slice(b"via-copy-to-guest");
    src.pool
        .copy_to_guest(slice.extent, slice.byte_offset(), &page42)
        .unwrap();
    expected[42 * PAGE_SIZE..43 * PAGE_SIZE].copy_from_slice(&page42);

    counting.reset_counts();
    let delta_direct = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_delta(job(913), HostArch::Arm64),
        &mut lineage,
    );
    assert_eq!(
        delta_direct.stats.clean_pages_reused,
        (num_pages - 1) as u64
    );
    assert_eq!(delta_direct.stats.dirty_pages_scanned, 1);
    assert_eq!(delta_direct.stats.memory_data_bytes_written, PAGE_SIZE_U64);
    assert!(
        counting.bytes_read() <= 2 * PAGE_SIZE_U64,
        "copy_to_guest delta read {} B",
        counting.bytes_read()
    );
    assert!(
        counting.bytes_written() <= 4 * PAGE_SIZE_U64,
        "copy_to_guest delta wrote {} B",
        counting.bytes_written()
    );

    let (dst2, dst2_thread, res2) =
        restore_sandbox(&store, &delta_direct.manifest_id, RestoreOptions::resume(1));
    let ra2 = res2.restored_spaces[0].1;
    let rb2 = res2.restored_spaces[1].1;
    assert_eq!(
        read_bytes(&dst2.mm, ra2, shared_va, expected.len()),
        expected
    );
    assert_eq!(
        read_bytes(&dst2.mm, rb2, shared_va, expected.len()),
        expected
    );

    teardown_sandbox(dst2, &dst2_thread, &[rb2, ra2], &[]);
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

#[test]
fn restore_leaves_shared_anon_clean_so_first_post_restore_delta_reads_only_written_page() {
    ensure_host();
    let counting = Arc::new(CountingStore::new());
    let store: Arc<dyn BlobStore> = counting.clone();

    let src = TestSandbox::new();
    let thread = src.quiescence.register();
    let as_a = src.mm.create_address_space(&thread).unwrap();
    let shared_va = 0x2200_0000u64;
    let num_pages = 64usize;
    let map_len = (num_pages as u64) * PAGE_SIZE_U64;
    let rw = Prot::READ.union(Prot::WRITE);

    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            map_len,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    let mut expected = fill_pattern_pages(num_pages, 0x52);
    for p in 0..num_pages {
        write_bytes(
            &src.mm,
            as_a,
            shared_va + (p as u64) * PAGE_SIZE_U64,
            &expected[p * PAGE_SIZE..(p + 1) * PAGE_SIZE],
        );
    }
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let full = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(920), HostArch::Arm64),
        &mut lineage,
    );
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);

    // Restore into a fresh sandbox, write one page, and take the first post-restore delta.
    let (mid, mid_thread, mut mid_res) =
        restore_sandbox(&store, &full.manifest_id, RestoreOptions::resume(1));
    let ma = mid_res.restored_spaces[0].1;
    let mb = mid_res.restored_spaces[1].1;

    let mut page23 = [0u8; PAGE_SIZE];
    page23[0] = 0xCC;
    page23[1..21].copy_from_slice(b"post-restore-page-23");
    write_bytes(&mid.mm, mb, shared_va + 23 * PAGE_SIZE_U64, &page23);
    expected[23 * PAGE_SIZE..24 * PAGE_SIZE].copy_from_slice(&page23);

    counting.reset_counts();
    let post_delta = capture_spaces(
        &mid,
        &store,
        &[(1, ma), (2, mb)],
        CaptureOptions::durable_delta(job(921), HostArch::Arm64),
        &mut mid_res.lineage,
    );
    assert_eq!(post_delta.stats.clean_pages_reused, (num_pages - 1) as u64);
    assert_eq!(post_delta.stats.dirty_pages_scanned, 1);
    assert_eq!(post_delta.stats.memory_data_bytes_written, PAGE_SIZE_U64);
    assert!(
        counting.bytes_read() <= 2 * PAGE_SIZE_U64,
        "first post-restore delta read {} B (expected proportional to 1 page)",
        counting.bytes_read()
    );
    assert!(
        counting.bytes_written() <= 4 * PAGE_SIZE_U64,
        "first post-restore delta wrote {} B (expected proportional to 1 page)",
        counting.bytes_written()
    );
    teardown_sandbox(mid, &mid_thread, &[mb, ma], &[]);

    // Restore again and verify every page and sharing across both address spaces.
    let (dst, dst_thread, dst_res) =
        restore_sandbox(&store, &post_delta.manifest_id, RestoreOptions::resume(1));
    let da = dst_res.restored_spaces[0].1;
    let db = dst_res.restored_spaces[1].1;
    assert_eq!(read_bytes(&dst.mm, da, shared_va, expected.len()), expected);
    assert_eq!(read_bytes(&dst.mm, db, shared_va, expected.len()), expected);
    write_bytes(&dst.mm, da, shared_va, b"shared-check");
    assert_eq!(read_bytes(&dst.mm, db, shared_va, 12), b"shared-check");
    teardown_sandbox(dst, &dst_thread, &[db, da], &[]);
}

#[test]
fn abandoned_and_failed_live_deltas_preserve_shared_anon_dirty_bits() {
    ensure_host();
    let counting = Arc::new(CountingStore::new());
    let store: Arc<dyn BlobStore> = counting.clone();

    let src = TestSandbox::new();
    let thread = src.quiescence.register();
    let as_a = src.mm.create_address_space(&thread).unwrap();
    let shared_va = 0x2300_0000u64;
    let num_pages = 16usize;
    let map_len = (num_pages as u64) * PAGE_SIZE_U64;
    let rw = Prot::READ.union(Prot::WRITE);

    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            map_len,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    let mut expected = fill_pattern_pages(num_pages, 0x63);
    for p in 0..num_pages {
        write_bytes(
            &src.mm,
            as_a,
            shared_va + (p as u64) * PAGE_SIZE_U64,
            &expected[p * PAGE_SIZE..(p + 1) * PAGE_SIZE],
        );
    }
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let _full = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(930), HostArch::Arm64),
        &mut lineage,
    );

    // Mutate page 5 before the abandoned deltas.
    let mut page5 = [0u8; PAGE_SIZE];
    page5[0] = 0xD5;
    page5[1..18].copy_from_slice(b"must-not-be-lost!");
    write_bytes(&src.mm, as_b, shared_va + 5 * PAGE_SIZE_U64, &page5);
    expected[5 * PAGE_SIZE..6 * PAGE_SIZE].copy_from_slice(&page5);

    let runs = src
        .mm
        .resident_runs_in_range(as_a, shared_va, shared_va + map_len)
        .unwrap();
    let slice = runs[0].1;
    assert!(src.pool.is_page_dirty(slice.extent, slice.start_page + 5));

    let spaces = [(1u64, as_a), (2u64, as_b)];
    let input = CaptureInput {
        quiescence: &src.quiescence,
        stw: &src.stw,
        tasks: &src.tasks,
        clock_rebase: Some(&src.clocks),
        mm: Some(&src.mm),
        address_spaces: &spaces,
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };

    // 1. Dropped before commit.
    let dropped_frozen = SnapshotEngine::prepare_snapshot_stw(
        &input,
        CaptureOptions::durable_delta(job(931), HostArch::Arm64),
        &lineage,
        |_| {},
    )
    .unwrap();
    drop(dropped_frozen);
    assert!(
        src.pool.is_page_dirty(slice.extent, slice.start_page + 5),
        "dropping uncommitted live delta must restore shared-anon dirty bit"
    );

    // 2. Commit fails on store error.
    counting.reset_counts();
    counting.fail_put_on.store(1, Ordering::Relaxed);
    let failing_frozen = SnapshotEngine::prepare_snapshot_stw(
        &input,
        CaptureOptions::durable_delta(job(932), HostArch::Arm64),
        &lineage,
        |_| {},
    )
    .unwrap();
    let err = failing_frozen
        .commit_to_store(&store)
        .expect_err("expected commit failure");
    assert!(matches!(err, SnapshotError::Blob(_)));
    assert!(
        src.pool.is_page_dirty(slice.extent, slice.start_page + 5),
        "failed live delta commit must restore shared-anon dirty bit"
    );

    // 3. Good delta captures page 5 and restores it cleanly.
    counting.reset_counts();
    let good_delta = capture_spaces(
        &src,
        &store,
        &spaces,
        CaptureOptions::durable_delta(job(933), HostArch::Arm64),
        &mut lineage,
    );
    assert_eq!(good_delta.stats.clean_pages_reused, (num_pages - 1) as u64);
    assert_eq!(good_delta.stats.dirty_pages_scanned, 1);
    assert_eq!(good_delta.stats.memory_data_bytes_written, PAGE_SIZE_U64);

    let (dst, dst_thread, res) =
        restore_sandbox(&store, &good_delta.manifest_id, RestoreOptions::resume(1));
    let ra = res.restored_spaces[0].1;
    let rb = res.restored_spaces[1].1;
    assert_eq!(read_bytes(&dst.mm, ra, shared_va, expected.len()), expected);
    assert_eq!(read_bytes(&dst.mm, rb, shared_va, expected.len()), expected);

    teardown_sandbox(dst, &dst_thread, &[rb, ra], &[]);
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

#[test]
fn post_stop_write_before_commit_is_excluded_from_live_delta_and_present_in_next() {
    ensure_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    let src = TestSandbox::new();
    let thread = src.quiescence.register();
    let as_a = src.mm.create_address_space(&thread).unwrap();
    let shared_va = 0x2400_0000u64;
    let num_pages = 16usize;
    let map_len = (num_pages as u64) * PAGE_SIZE_U64;
    let rw = Prot::READ.union(Prot::WRITE);

    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            map_len,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    let mut expected_snap2 = fill_pattern_pages(num_pages, 0x74);
    for p in 0..num_pages {
        write_bytes(
            &src.mm,
            as_a,
            shared_va + (p as u64) * PAGE_SIZE_U64,
            &expected_snap2[p * PAGE_SIZE..(p + 1) * PAGE_SIZE],
        );
    }
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();
    let spaces = [(1u64, as_a), (2u64, as_b)];

    let mut lineage = SnapshotLineage::new();
    let _full = capture_spaces(
        &src,
        &store,
        &spaces,
        CaptureOptions::durable_full(job(940), HostArch::Arm64),
        &mut lineage,
    );

    // Write page 2 BEFORE the stop of delta 2.
    let mut page2_before = [0u8; PAGE_SIZE];
    page2_before[0] = 0xB2;
    page2_before[1..18].copy_from_slice(b"snap2-before-stop");
    write_bytes(&src.mm, as_b, shared_va + 2 * PAGE_SIZE_U64, &page2_before);
    expected_snap2[2 * PAGE_SIZE..3 * PAGE_SIZE].copy_from_slice(&page2_before);

    let input = CaptureInput {
        quiescence: &src.quiescence,
        stw: &src.stw,
        tasks: &src.tasks,
        clock_rebase: Some(&src.clocks),
        mm: Some(&src.mm),
        address_spaces: &spaces,
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let frozen2 = SnapshotEngine::prepare_snapshot_stw(
        &input,
        CaptureOptions::durable_delta(job(941), HostArch::Arm64),
        &lineage,
        |_| {},
    )
    .unwrap();

    // After STW resumed and BEFORE delta 2 commits, overwrite both the dirty page (2)
    // and a previously clean page (9).
    let mut expected_snap3 = expected_snap2.clone();
    let mut page2_after = [0u8; PAGE_SIZE];
    page2_after[0] = 0xC2;
    page2_after[1..17].copy_from_slice(b"snap3-after-stop");
    write_bytes(&src.mm, as_a, shared_va + 2 * PAGE_SIZE_U64, &page2_after);
    expected_snap3[2 * PAGE_SIZE..3 * PAGE_SIZE].copy_from_slice(&page2_after);

    let mut page9_after = [0u8; PAGE_SIZE];
    page9_after[0] = 0xC9;
    page9_after[1..21].copy_from_slice(b"snap3-page-9-mutated");
    write_bytes(&src.mm, as_b, shared_va + 9 * PAGE_SIZE_U64, &page9_after);
    expected_snap3[9 * PAGE_SIZE..10 * PAGE_SIZE].copy_from_slice(&page9_after);

    // Commit delta 2 and verify it captured ONLY the pre-stop state.
    let snap2 = frozen2.commit_to_store(&store).unwrap();
    lineage = snap2.lineage.clone();
    {
        let (dst, dst_thread, res) =
            restore_sandbox(&store, &snap2.manifest_id, RestoreOptions::resume(1));
        let ra = res.restored_spaces[0].1;
        let rb = res.restored_spaces[1].1;
        assert_eq!(
            read_bytes(&dst.mm, ra, shared_va, expected_snap2.len()),
            expected_snap2,
            "delta 2 must not include post-stop writes"
        );
        assert_eq!(
            read_bytes(&dst.mm, rb, shared_va, expected_snap2.len()),
            expected_snap2,
            "delta 2 as_b must not include post-stop writes"
        );
        teardown_sandbox(dst, &dst_thread, &[rb, ra], &[]);
    }

    // Delta 3 must include both post-stop writes (page 2 and page 9).
    let snap3 = capture_spaces(
        &src,
        &store,
        &spaces,
        CaptureOptions::durable_delta(job(942), HostArch::Arm64),
        &mut lineage,
    );
    assert_eq!(snap3.stats.clean_pages_reused, (num_pages - 2) as u64);
    assert_eq!(snap3.stats.dirty_pages_scanned, 2);
    {
        let (dst, dst_thread, res) =
            restore_sandbox(&store, &snap3.manifest_id, RestoreOptions::resume(1));
        let ra = res.restored_spaces[0].1;
        let rb = res.restored_spaces[1].1;
        assert_eq!(
            read_bytes(&dst.mm, ra, shared_va, expected_snap3.len()),
            expected_snap3,
            "delta 3 must include both post-stop writes"
        );
        assert_eq!(
            read_bytes(&dst.mm, rb, shared_va, expected_snap3.len()),
            expected_snap3,
            "delta 3 as_b must include both post-stop writes"
        );
        teardown_sandbox(dst, &dst_thread, &[rb, ra], &[]);
    }

    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

/// A page whose backing was replaced by a fresh, never-written extent has a clear dirty
/// bit and a clean-page record from the earlier snapshot. The record names another
/// extent, so the delta must read the page and not reuse the record.
#[test]
fn delta_does_not_reuse_the_record_of_a_page_whose_extent_was_replaced() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();
    let as_a = src.mm.create_address_space(&thread).unwrap();
    let va = 0x2300_0000u64;
    let page_run = |sb: &TestSandbox| {
        let runs = sb
            .mm
            .resident_runs_in_range(as_a, va, va + PAGE_SIZE_U64)
            .unwrap();
        assert_eq!(runs.len(), 1, "page is not resident: {runs:?}");
        runs[0].1
    };

    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            va,
            PAGE_SIZE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&src.mm, as_a, va, &[0x5A; PAGE_SIZE]);
    let old = page_run(&src);

    let mut lineage = SnapshotLineage::new();
    let _full = capture_spaces(
        &src,
        &store,
        &[(1, as_a)],
        CaptureOptions::durable_full(job(960), HostArch::Arm64),
        &mut lineage,
    );

    // A read fault in a read-only mapping brings in a zero page without marking it dirty.
    src.mm.munmap(&thread, as_a, va, PAGE_SIZE_U64).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            va,
            PAGE_SIZE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    src.mm.handle_fault(as_a, va, Access::READ).unwrap();
    let new = page_run(&src);
    assert_ne!(new.extent, old.extent);
    assert!(!src.pool.is_page_dirty(new.extent, new.start_page));

    let delta = capture_spaces(
        &src,
        &store,
        &[(1, as_a)],
        CaptureOptions::durable_delta(job(961), HostArch::Arm64),
        &mut lineage,
    );
    assert_eq!(delta.stats.clean_pages_reused, 0);

    let (dst, dst_thread, res) =
        restore_sandbox(&store, &delta.manifest_id, RestoreOptions::resume(1));
    let ra = res.restored_spaces[0].1;
    assert_eq!(read_bytes(&dst.mm, ra, va, PAGE_SIZE), vec![0u8; PAGE_SIZE]);
    teardown_sandbox(dst, &dst_thread, &[ra], &res.lazy_backing_files);
    teardown_sandbox(src, &thread, &[as_a], &[]);
}
