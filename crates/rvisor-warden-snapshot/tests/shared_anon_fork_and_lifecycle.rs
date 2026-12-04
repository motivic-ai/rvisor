#![forbid(unsafe_code)]

//! Shared anonymous `MAP_SHARED` snapshot tests: post-restore deltas, unmap, fork CoW, and extent release.

mod shared_anon_common;

use rvisor_blob::{BlobStore, MemoryStore};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_SHARED};
use rvisor_kernel_arch::arm64::Arm64;
use rvisor_kernel_core::Prot;
use rvisor_protocol::HostArch;
use rvisor_warden_snapshot::{
    CaptureInput, CaptureOptions, RestoreInput, RestoreOptions, SchemaRegistry, SnapshotEngine,
    SnapshotLineage,
};
use shared_anon_common::{
    PAGE_SIZE_U64, TestSandbox, assert_shared_anon_vma, capture_spaces, job, read_bytes,
    restore_sandbox, teardown_sandbox, write_bytes,
};
use std::sync::Arc;

#[test]
fn delta_snapshot_after_restore_preserves_shared_anon_and_untouched_pages() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x2000_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            3 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&src.mm, as_a, shared_va, &[0x11; 64]);
    write_bytes(&src.mm, as_a, shared_va + PAGE_SIZE_U64, &[0x22; 64]);
    write_bytes(&src.mm, as_a, shared_va + 2 * PAGE_SIZE_U64, &[0x33; 64]);

    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    // Snapshot 1 (Full).
    let mut lineage0 = SnapshotLineage::new();
    let cap1 = CaptureInput {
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
    let snap1 = SnapshotEngine::capture_snapshot(
        &cap1,
        &store,
        CaptureOptions::durable_full(job(301), HostArch::Arm64),
        &mut lineage0,
        |_| {},
    )
    .unwrap();

    // Restore 1 into fresh sandbox.
    let mid = TestSandbox::new();
    let mid_thread = mid.quiescence.register();
    let schema = SchemaRegistry::new();
    let mut r_in1 = RestoreInput {
        schema_registry: &schema,
        clock_rebase: &mid.clocks,
        tasks: Some(&mid.tasks),
        mm: Some(&mid.mm),
        thread: Some(&mid_thread),
        deferred: None,
        tables: &mut [],
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let res1 = SnapshotEngine::restore_snapshot(
        &store,
        &snap1.manifest_id,
        RestoreOptions::resume(1),
        &mut r_in1,
    )
    .unwrap();
    let (a1, b1) = (res1.restored_spaces[0].1, res1.restored_spaces[1].1);
    assert!(res1.lazy_backing_files.is_empty());
    assert_eq!(res1.lineage.shared_anon_extents.len(), 1);
    assert!(res1.lineage.shared_anon_fcs.is_empty());
    assert_shared_anon_vma(&mid.mm, a1, shared_va, 3 * PAGE_SIZE_U64);
    assert_shared_anon_vma(&mid.mm, b1, shared_va, 3 * PAGE_SIZE_U64);

    write_bytes(&mid.mm, b1, shared_va + PAGE_SIZE_U64, &[0x99; 64]);
    assert_eq!(
        read_bytes(&mid.mm, a1, shared_va + PAGE_SIZE_U64, 64),
        vec![0x99; 64]
    );

    // Snapshot 2 (Delta) from restored sandbox using `res1.lineage`!
    let mut lineage1 = res1.lineage;
    let cap2 = CaptureInput {
        quiescence: &mid.quiescence,
        stw: &mid.stw,
        tasks: &mid.tasks,
        clock_rebase: Some(&mid.clocks),
        mm: Some(&mid.mm),
        address_spaces: &[(1, a1), (2, b1)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let snap2 = SnapshotEngine::capture_snapshot(
        &cap2,
        &store,
        CaptureOptions::durable_delta(job(301), HostArch::Arm64),
        &mut lineage1,
        |_| {},
    )
    .unwrap();

    // Shared-anon object_id set must stay stable across restore -> delta capture.
    assert_eq!(
        snap2.manifest.file_contents, snap1.manifest.file_contents,
        "delta capture after restore must reuse the same shared-anon object IDs"
    );
    assert_eq!(
        snap2.stats.memory_data_bytes_written, PAGE_SIZE_U64,
        "only the mutated page should be uploaded in the delta"
    );

    // Restore 2 into a third fresh sandbox and verify delta mutation + untouched lazy pages + live sharing!
    let dst = TestSandbox::new();
    let dst_thread = dst.quiescence.register();
    let mut r_in2 = RestoreInput {
        schema_registry: &schema,
        clock_rebase: &dst.clocks,
        tasks: Some(&dst.tasks),
        mm: Some(&dst.mm),
        thread: Some(&dst_thread),
        deferred: None,
        tables: &mut [],
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let res2 = SnapshotEngine::restore_snapshot(
        &store,
        &snap2.manifest_id,
        RestoreOptions::resume(1),
        &mut r_in2,
    )
    .unwrap();
    let (a2, b2) = (res2.restored_spaces[0].1, res2.restored_spaces[1].1);

    // Verify all 3 pages (untouched page 0, delta-mutated page 1, untouched page 2).
    assert_eq!(read_bytes(&dst.mm, a2, shared_va, 64), vec![0x11; 64]);
    assert_eq!(read_bytes(&dst.mm, b2, shared_va, 64), vec![0x11; 64]);
    assert_eq!(
        read_bytes(&dst.mm, a2, shared_va + PAGE_SIZE_U64, 64),
        vec![0x99; 64]
    );
    assert_eq!(
        read_bytes(&dst.mm, b2, shared_va + PAGE_SIZE_U64, 64),
        vec![0x99; 64]
    );
    assert_eq!(
        read_bytes(&dst.mm, a2, shared_va + 2 * PAGE_SIZE_U64, 64),
        vec![0x33; 64]
    );
    assert_eq!(
        read_bytes(&dst.mm, b2, shared_va + 2 * PAGE_SIZE_U64, 64),
        vec![0x33; 64]
    );

    // Verify live sharing STILL works after second restore (both directions).
    write_bytes(&dst.mm, a2, shared_va, &[0xAA; 64]);
    assert_eq!(read_bytes(&dst.mm, b2, shared_va, 64), vec![0xAA; 64]);
    write_bytes(&dst.mm, b2, shared_va + 2 * PAGE_SIZE_U64, &[0xBB; 64]);
    assert_eq!(
        read_bytes(&dst.mm, a2, shared_va + 2 * PAGE_SIZE_U64, 64),
        vec![0xBB; 64]
    );

    for (_, as_h) in res2.restored_spaces {
        dst.mm.destroy_address_space(&dst_thread, as_h).unwrap();
    }
    for fc in res2.lazy_backing_files {
        dst.mm.destroy_file_content(&dst_thread, fc).unwrap();
    }
    drop(dst.mm);
    assert_eq!(dst.pool.live_frames(), 0);

    for (_, as_h) in res1.restored_spaces {
        mid.mm.destroy_address_space(&mid_thread, as_h).unwrap();
    }
    for fc in res1.lazy_backing_files {
        mid.mm.destroy_file_content(&mid_thread, fc).unwrap();
    }
    drop(mid.mm);
    assert_eq!(mid.pool.live_frames(), 0);

    src.mm.destroy_address_space(&thread, as_b).unwrap();
    src.mm.destroy_address_space(&thread, as_a).unwrap();
    drop(src.mm);
    assert_eq!(src.pool.live_frames(), 0);
}

#[test]
fn second_full_and_delta_snapshot_after_restore_and_partial_unmap() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x1600_0000u64;
    let extra_va = 0x1700_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            3 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&src.mm, as_a, shared_va, &[0x11; 32]);
    write_bytes(&src.mm, as_a, shared_va + PAGE_SIZE_U64, &[0x22; 32]);
    write_bytes(&src.mm, as_a, shared_va + 2 * PAGE_SIZE_U64, &[0x33; 32]);
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage0 = SnapshotLineage::new();
    let snap1 = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(803), HostArch::Arm64),
        &mut lineage0,
    );

    let (mid, mid_thread, res1) =
        restore_sandbox(&store, &snap1.manifest_id, RestoreOptions::resume(1));
    let (a1, b1) = (res1.restored_spaces[0].1, res1.restored_spaces[1].1);
    write_bytes(&mid.mm, a1, shared_va + PAGE_SIZE_U64, &[0x77; 32]);
    mid.mm
        .mmap_anonymous(
            &mid_thread,
            a1,
            extra_va,
            PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&mid.mm, a1, extra_va, &[0x55; 32]);

    let mut lineage1 = res1.lineage;
    let snap_full2 = capture_spaces(
        &mid,
        &store,
        &[(1, a1), (2, b1)],
        CaptureOptions::durable_full(job(804), HostArch::Arm64),
        &mut lineage1,
    );
    assert_eq!(snap_full2.manifest.file_contents.len(), 2);
    assert_eq!(
        snap_full2.manifest.file_contents[0].object_id,
        snap1.manifest.file_contents[0].object_id
    );
    assert_ne!(
        snap_full2.manifest.file_contents[1].object_id,
        snap1.manifest.file_contents[0].object_id
    );

    let (dst_full, dst_full_thread, res_full) =
        restore_sandbox(&store, &snap_full2.manifest_id, RestoreOptions::resume(1));
    let (af, bf) = (res_full.restored_spaces[0].1, res_full.restored_spaces[1].1);
    assert_eq!(
        read_bytes(&dst_full.mm, bf, shared_va + PAGE_SIZE_U64, 32),
        vec![0x77; 32]
    );
    assert_eq!(read_bytes(&dst_full.mm, af, extra_va, 32), vec![0x55; 32]);
    write_bytes(&dst_full.mm, bf, shared_va, &[0x88; 32]);
    assert_eq!(read_bytes(&dst_full.mm, af, shared_va, 32), vec![0x88; 32]);

    dst_full
        .mm
        .munmap(
            &dst_full_thread,
            af,
            shared_va + 2 * PAGE_SIZE_U64,
            PAGE_SIZE_U64,
        )
        .unwrap();
    dst_full
        .mm
        .munmap(
            &dst_full_thread,
            bf,
            shared_va + 2 * PAGE_SIZE_U64,
            PAGE_SIZE_U64,
        )
        .unwrap();
    let mut lineage2 = res_full.lineage;
    let snap_delta = capture_spaces(
        &dst_full,
        &store,
        &[(1, af), (2, bf)],
        CaptureOptions::durable_delta(job(804), HostArch::Arm64),
        &mut lineage2,
    );
    assert_eq!(snap_delta.manifest.file_contents[0].size, 2 * PAGE_SIZE_U64);

    let (dst_delta, dst_delta_thread, res_delta) =
        restore_sandbox(&store, &snap_delta.manifest_id, RestoreOptions::resume(1));
    let (ad, bd) = (
        res_delta.restored_spaces[0].1,
        res_delta.restored_spaces[1].1,
    );
    assert_shared_anon_vma(&dst_delta.mm, ad, shared_va, 2 * PAGE_SIZE_U64);
    assert_eq!(read_bytes(&dst_delta.mm, ad, shared_va, 32), vec![0x88; 32]);
    assert_eq!(
        read_bytes(&dst_delta.mm, bd, shared_va + PAGE_SIZE_U64, 32),
        vec![0x77; 32]
    );
    let tree = res_delta.extent_tree.as_ref().unwrap();
    assert!(
        tree.lookup_page(snap_delta.manifest.file_contents[0].object_id, 2)
            .unwrap()
            .is_none(),
        "unmapped page 2 must be removed from the delta extent tree"
    );

    teardown_sandbox(
        dst_delta,
        &dst_delta_thread,
        &[ad, bd],
        &res_delta.lazy_backing_files,
    );
    teardown_sandbox(
        dst_full,
        &dst_full_thread,
        &[af, bf],
        &res_full.lazy_backing_files,
    );
    teardown_sandbox(mid, &mid_thread, &[a1, b1], &res1.lazy_backing_files);
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

#[test]
fn unmapped_restored_shared_anon_object_id_is_not_reused_by_delta() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let va1 = 0x1680_0000u64;
    let va2 = 0x1690_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            va1,
            PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&src.mm, as_a, va1, b"first-shared-obj");

    let mut lineage0 = SnapshotLineage::new();
    let snap1 = capture_spaces(
        &src,
        &store,
        &[(1, as_a)],
        CaptureOptions::durable_full(job(808), HostArch::Arm64),
        &mut lineage0,
    );
    let oid1 = snap1.manifest.file_contents[0].object_id;

    let (mid, mid_thread, res1) =
        restore_sandbox(&store, &snap1.manifest_id, RestoreOptions::resume(1));
    let a1 = res1.restored_spaces[0].1;
    mid.mm.munmap(&mid_thread, a1, va1, PAGE_SIZE_U64).unwrap();

    let mut lineage1 = res1.lineage;
    let snap_unmap = capture_spaces(
        &mid,
        &store,
        &[(1, a1)],
        CaptureOptions::durable_delta(job(808), HostArch::Arm64),
        &mut lineage1,
    );
    assert!(snap_unmap.manifest.file_contents.is_empty());

    mid.mm
        .mmap_anonymous(
            &mid_thread,
            a1,
            va2,
            PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&mid.mm, a1, va2, b"second-shared-obj");

    let snap_new = capture_spaces(
        &mid,
        &store,
        &[(1, a1)],
        CaptureOptions::durable_delta(job(808), HostArch::Arm64),
        &mut lineage1,
    );
    assert_eq!(snap_new.manifest.file_contents.len(), 1);
    assert_ne!(snap_new.manifest.file_contents[0].object_id, oid1);

    let (dst, dst_thread, res2) =
        restore_sandbox(&store, &snap_new.manifest_id, RestoreOptions::resume(1));
    let a2 = res2.restored_spaces[0].1;
    assert_eq!(read_bytes(&dst.mm, a2, va2, 17), b"second-shared-obj");

    teardown_sandbox(dst, &dst_thread, &[a2], &res2.lazy_backing_files);
    teardown_sandbox(mid, &mid_thread, &[a1], &res1.lazy_backing_files);
    teardown_sandbox(src, &thread, &[as_a], &[]);
}

#[test]
fn fork_cow_after_restore_preserves_shared_anon_across_parent_child_and_sibling() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x1800_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            2 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&src.mm, as_a, shared_va, b"before-fork-after-restore");
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let snap = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(805), HostArch::Arm64),
        &mut lineage,
    );

    let (dst, dst_thread, restored) =
        restore_sandbox(&store, &snap.manifest_id, RestoreOptions::resume(1));
    let (ra, rb) = (restored.restored_spaces[0].1, restored.restored_spaces[1].1);
    let rc = dst.mm.fork_cow(&dst_thread, ra).unwrap();
    assert_shared_anon_vma(&dst.mm, rc, shared_va, 2 * PAGE_SIZE_U64);

    assert_eq!(
        read_bytes(&dst.mm, rc, shared_va, 25),
        b"before-fork-after-restore"
    );
    write_bytes(&dst.mm, rc, shared_va, b"written-by-post-restore-C");
    assert_eq!(
        read_bytes(&dst.mm, ra, shared_va, 25),
        b"written-by-post-restore-C"
    );
    assert_eq!(
        read_bytes(&dst.mm, rb, shared_va, 25),
        b"written-by-post-restore-C"
    );

    teardown_sandbox(
        dst,
        &dst_thread,
        &[rc, ra, rb],
        &restored.lazy_backing_files,
    );
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

#[test]
fn munmap_and_exit_release_all_shared_anon_extents() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x1a00_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            4 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    for i in 0..4u64 {
        write_bytes(
            &src.mm,
            as_a,
            shared_va + i * PAGE_SIZE_U64,
            &[0x40 + i as u8; 16],
        );
    }
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let snap = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(806), HostArch::Arm64),
        &mut lineage,
    );

    let (dst, dst_thread, restored) =
        restore_sandbox(&store, &snap.manifest_id, RestoreOptions::resume(1));
    let (ra, rb) = (restored.restored_spaces[0].1, restored.restored_spaces[1].1);
    let baseline_frames = dst.pool.live_frames();
    assert!(baseline_frames >= 4);

    dst.mm
        .munmap(&dst_thread, ra, shared_va, 4 * PAGE_SIZE_U64)
        .unwrap();
    assert_eq!(dst.pool.live_frames(), baseline_frames);

    dst.mm
        .munmap(&dst_thread, rb, shared_va, 2 * PAGE_SIZE_U64)
        .unwrap();
    assert_eq!(dst.pool.live_frames(), baseline_frames - 2);

    dst.mm
        .munmap(
            &dst_thread,
            rb,
            shared_va + 2 * PAGE_SIZE_U64,
            2 * PAGE_SIZE_U64,
        )
        .unwrap();
    assert_eq!(dst.pool.live_frames(), baseline_frames - 4);

    teardown_sandbox(dst, &dst_thread, &[ra, rb], &restored.lazy_backing_files);
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}
