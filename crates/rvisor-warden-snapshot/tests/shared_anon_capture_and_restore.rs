#![forbid(unsafe_code)]

//! Shared anonymous `MAP_SHARED` snapshot tests: capture, restore, aliasing, demand-zero, and preload.

mod shared_anon_common;

use core::sync::atomic::Ordering;
use rvisor_blob::{BlobStore, MemoryStore};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_SHARED};
use rvisor_kernel_arch::arm64::Arm64;
use rvisor_kernel_core::Prot;
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_kernel_mm::{MappingFlags, MappingKind};
use rvisor_kernel_table::DeferredList;
use rvisor_protocol::HostArch;
use rvisor_warden_snapshot::{
    BlobProfile, CaptureInput, CaptureOptions, ExtentBacking, ExtentTreeConfig, ExtentTreeWriter,
    ExtentUpdate, FileContentDesc, LogicalPageRange, MemorySpaceDesc, RestoreInput, RestoreOptions,
    SchemaRegistry, SnapshotEngine, SnapshotLineage, VmaSnapshotDesc, address_space_object_id,
    is_shared_anon_object_id, shared_anon_object_id,
};
use shared_anon_common::{
    CountingStore, PAGE_SIZE_U64, TestSandbox, assert_shared_anon_vma, capture_spaces,
    commit_manifest_with_memory, commit_manifest_with_tree, job, read_bytes, read_host_extent_run,
    restore_sandbox, teardown_sandbox, write_bytes,
};
use std::sync::Arc;

#[test]
fn full_snapshot_restore_preserves_shared_anon_across_forked_spaces() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x1000_0000u64;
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
    write_bytes(&src.mm, as_a, shared_va, b"initial-page-0-data");
    write_bytes(
        &src.mm,
        as_a,
        shared_va + PAGE_SIZE_U64,
        b"initial-page-1-data",
    );

    // Fork space B from space A: both share the anonymous MAP_SHARED pages.
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();
    assert_eq!(
        read_bytes(&src.mm, as_b, shared_va, 19),
        b"initial-page-0-data"
    );

    let mut lineage = SnapshotLineage::new();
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
    let opts = CaptureOptions::durable_full(job(100), HostArch::Arm64);
    let committed =
        SnapshotEngine::capture_snapshot(&input, &store, opts, &mut lineage, |_| {}).unwrap();

    // Shared anonymous backing is deduplicated into a shared-anon FileContentDesc.
    assert!(
        !committed.manifest.file_contents.is_empty(),
        "expected shared-anon FileContentDesc in manifest"
    );
    assert!(
        committed
            .manifest
            .file_contents
            .iter()
            .all(|fc| is_shared_anon_object_id(fc.object_id))
    );

    // Verify both RestoreMode::Resume and RestoreMode::Clone preserve A <-> B sharing.
    for (idx, restore_opts) in [
        RestoreOptions::resume(1),
        RestoreOptions::clone_sandbox(1, job(200), Some("clone-net".into())),
    ]
    .into_iter()
    .enumerate()
    {
        let dst = TestSandbox::new();
        let dst_thread = dst.quiescence.register();
        let schema = SchemaRegistry::new();
        let mut deferred = DeferredList::new();
        let mut r_input = RestoreInput {
            schema_registry: &schema,
            clock_rebase: &dst.clocks,
            tasks: Some(&dst.tasks),
            mm: Some(&dst.mm),
            thread: Some(&dst_thread),
            deferred: Some(&mut deferred),
            tables: &mut [],
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let restored = SnapshotEngine::restore_snapshot(
            &store,
            &committed.manifest_id,
            restore_opts,
            &mut r_input,
        )
        .unwrap();

        assert_eq!(restored.restored_spaces.len(), 2);
        assert!(restored.restored_files.is_empty());
        assert!(
            restored.lazy_backing_files.is_empty(),
            "shared-anon objects restore as anonymous MAP_SHARED, not lazy FileContents"
        );

        let ra = restored.restored_spaces[0].1;
        let rb = restored.restored_spaces[1].1;
        assert_shared_anon_vma(&dst.mm, ra, shared_va, 2 * PAGE_SIZE_U64);
        assert_shared_anon_vma(&dst.mm, rb, shared_va, 2 * PAGE_SIZE_U64);

        // 1. Pre-snapshot bytes visible in both spaces.
        assert_eq!(
            read_bytes(&dst.mm, ra, shared_va, 19),
            b"initial-page-0-data",
            "mode {idx}: space A pre-snapshot page 0"
        );
        assert_eq!(
            read_bytes(&dst.mm, rb, shared_va + PAGE_SIZE_U64, 19),
            b"initial-page-1-data",
            "mode {idx}: space B pre-snapshot page 1"
        );

        // 2. Write through space A -> immediately visible in space B.
        write_bytes(&dst.mm, ra, shared_va, b"written-by-space-AA");
        assert_eq!(
            read_bytes(&dst.mm, rb, shared_va, 19),
            b"written-by-space-AA",
            "mode {idx}: space B must observe space A write"
        );

        // 3. Write through space B -> immediately visible in space A.
        write_bytes(
            &dst.mm,
            rb,
            shared_va + PAGE_SIZE_U64,
            b"written-by-space-BB",
        );
        assert_eq!(
            read_bytes(&dst.mm, ra, shared_va + PAGE_SIZE_U64, 19),
            b"written-by-space-BB",
            "mode {idx}: space A must observe space B write"
        );

        for (_, as_h) in restored.restored_spaces {
            dst.mm.destroy_address_space(&dst_thread, as_h).unwrap();
        }
        for fc in restored.lazy_backing_files {
            dst.mm.destroy_file_content(&dst_thread, fc).unwrap();
        }
        // Only the trampoline page (1 frame) remains live until MmManager drops.
        drop(dst.mm);
        assert_eq!(dst.pool.live_frames(), 0, "mode {idx}: zero leaked frames");
    }

    src.mm.destroy_address_space(&thread, as_b).unwrap();
    src.mm.destroy_address_space(&thread, as_a).unwrap();
    drop(src.mm);
    assert_eq!(src.pool.live_frames(), 0);
}

#[test]
fn subrange_offset_mapping_preserves_shared_anon_aliasing() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let va_a = 0x3000_0000u64;
    let va_b = 0x4000_0000u64;

    let as_a = src.mm.create_address_space(&thread).unwrap();
    let as_b = src.mm.create_address_space(&thread).unwrap();

    // Space A maps [0..2 pages], Space B maps [page 1..page 2] of the SAME shared extent.
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            va_a,
            2 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_b,
            va_b,
            PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();

    let shared_slice = src.pool.alloc_extent(2).unwrap();
    src.mm
        .map_shared_anon_slice(as_a, va_a, shared_slice)
        .unwrap();
    src.mm
        .map_shared_anon_slice(as_b, va_b, shared_slice.subrange(1, 1).unwrap())
        .unwrap();
    src.pool.release_range(shared_slice).unwrap();

    write_bytes(&src.mm, as_a, va_a, &[0xA0; 32]);
    write_bytes(&src.mm, as_a, va_a + PAGE_SIZE_U64, &[0xB1; 32]);
    assert_eq!(read_bytes(&src.mm, as_b, va_b, 32), vec![0xB1; 32]);

    // Capture Full snapshot S1.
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
        CaptureOptions::durable_full(job(401), HostArch::Arm64),
        &mut lineage0,
        |_| {},
    )
    .unwrap();
    assert_eq!(snap1.manifest.file_contents.len(), 1);
    assert_eq!(snap1.manifest.file_contents[0].size, 2 * PAGE_SIZE_U64);

    // Restore 1 and verify offset aliasing.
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
    assert_shared_anon_vma(&mid.mm, a1, va_a, 2 * PAGE_SIZE_U64);
    assert_shared_anon_vma(&mid.mm, b1, va_b, PAGE_SIZE_U64);

    let pinned_b = mid.mm.pin_backing(b1, va_b, PAGE_SIZE_U64, true).unwrap();
    assert_eq!(&read_host_extent_run(pinned_b.extent)[..32], &[0xB1; 32]);
    drop(pinned_b);

    assert_eq!(read_bytes(&mid.mm, a1, va_a, 32), vec![0xA0; 32]);
    assert_eq!(
        read_bytes(&mid.mm, a1, va_a + PAGE_SIZE_U64, 32),
        vec![0xB1; 32]
    );
    assert_eq!(read_bytes(&mid.mm, b1, va_b, 32), vec![0xB1; 32]);

    // Write to page 1 in space A -> appears at offset 0 of space B.
    write_bytes(&mid.mm, a1, va_a + PAGE_SIZE_U64, &[0xCC; 32]);
    assert_eq!(read_bytes(&mid.mm, b1, va_b, 32), vec![0xCC; 32]);

    // Write to offset 0 in space B -> appears at page 1 of space A, page 0 untouched.
    write_bytes(&mid.mm, b1, va_b, &[0xDD; 32]);
    assert_eq!(
        read_bytes(&mid.mm, a1, va_a + PAGE_SIZE_U64, 32),
        vec![0xDD; 32]
    );
    assert_eq!(read_bytes(&mid.mm, a1, va_a, 32), vec![0xA0; 32]);

    // Delta snapshot S2 + Restore 2: sub-range offset aliasing must STILL hold!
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
        CaptureOptions::durable_delta(job(401), HostArch::Arm64),
        &mut lineage1,
        |_| {},
    )
    .unwrap();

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

    assert_eq!(read_bytes(&dst.mm, a2, va_a, 32), vec![0xA0; 32]);
    assert_eq!(
        read_bytes(&dst.mm, a2, va_a + PAGE_SIZE_U64, 32),
        vec![0xDD; 32]
    );
    assert_eq!(read_bytes(&dst.mm, b2, va_b, 32), vec![0xDD; 32]);

    write_bytes(&dst.mm, a2, va_a + PAGE_SIZE_U64, &[0xEE; 32]);
    assert_eq!(read_bytes(&dst.mm, b2, va_b, 32), vec![0xEE; 32]);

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
fn demand_zero_shared_anon_without_resident_pages_restores_and_recaptures() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let va = 0x5000_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            va,
            2 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();

    let mut lineage0 = SnapshotLineage::new();
    let snap1 = capture_spaces(
        &src,
        &store,
        &[(1, as_a)],
        CaptureOptions::durable_full(job(501), HostArch::Arm64),
        &mut lineage0,
    );
    assert!(snap1.manifest.file_contents.is_empty());
    let captured_vma = snap1.manifest.memory_spaces[0]
        .vmas
        .iter()
        .find(|v| v.start == va && v.len == 2 * PAGE_SIZE_U64)
        .expect("captured demand-zero VMA");
    assert_eq!(
        captured_vma.flags,
        MappingFlags::SHARED.union(MappingFlags::ANONYMOUS).0
    );
    assert!(captured_vma.file_object_id.is_none());

    let (mid, mid_thread, res1) =
        restore_sandbox(&store, &snap1.manifest_id, RestoreOptions::resume(1));
    let a1 = res1.restored_spaces[0].1;
    assert!(res1.lazy_backing_files.is_empty());
    assert_shared_anon_vma(&mid.mm, a1, va, 2 * PAGE_SIZE_U64);
    assert_eq!(
        read_bytes(&mid.mm, a1, va, 2 * PAGE_SIZE),
        vec![0u8; 2 * PAGE_SIZE]
    );

    write_bytes(&mid.mm, a1, va, b"demand-zero-page-0");
    write_bytes(&mid.mm, a1, va + PAGE_SIZE_U64, b"demand-zero-page-1");
    let pinned = mid.mm.pin_backing(a1, va, 2 * PAGE_SIZE_U64, true).unwrap();
    let pinned_bytes = read_host_extent_run(pinned.extent);
    assert_eq!(&pinned_bytes[..18], b"demand-zero-page-0");
    assert_eq!(
        &pinned_bytes[PAGE_SIZE..PAGE_SIZE + 18],
        b"demand-zero-page-1"
    );
    drop(pinned);

    let mut lineage1 = res1.lineage;
    let snap2 = capture_spaces(
        &mid,
        &store,
        &[(1, a1)],
        CaptureOptions::durable_delta(job(501), HostArch::Arm64),
        &mut lineage1,
    );
    assert_eq!(snap2.manifest.file_contents.len(), 1);
    assert!(is_shared_anon_object_id(
        snap2.manifest.file_contents[0].object_id
    ));

    let (dst, dst_thread, res2) =
        restore_sandbox(&store, &snap2.manifest_id, RestoreOptions::resume(1));
    let a2 = res2.restored_spaces[0].1;
    assert!(res2.lazy_backing_files.is_empty());
    assert_shared_anon_vma(&dst.mm, a2, va, 2 * PAGE_SIZE_U64);
    assert_eq!(read_bytes(&dst.mm, a2, va, 18), b"demand-zero-page-0");
    assert_eq!(
        read_bytes(&dst.mm, a2, va + PAGE_SIZE_U64, 18),
        b"demand-zero-page-1"
    );

    teardown_sandbox(dst, &dst_thread, &[a2], &res2.lazy_backing_files);
    teardown_sandbox(mid, &mid_thread, &[a1], &res1.lazy_backing_files);
    teardown_sandbox(src, &thread, &[as_a], &[]);
}

#[test]
fn shared_file_tail_page_keeps_original_byte_length() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let va = 0x1000_0000;
    let size = PAGE_SIZE_U64 + 17;
    let oid = shared_anon_object_id(1);
    let id = commit_manifest_with_memory(
        &store,
        710,
        vec![FileContentDesc {
            object_id: oid,
            size,
        }],
        vec![MemorySpaceDesc {
            object_id: address_space_object_id(1),
            brk_start: 0,
            brk_current: 0,
            vmas: vec![VmaSnapshotDesc {
                start: va,
                len: 2 * PAGE_SIZE_U64,
                prot: Prot::READ.0,
                kind: MappingKind::Anonymous as u8,
                flags: MappingFlags::SHARED.0,
                file_object_id: Some(oid),
                file_offset: 0,
            }],
        }],
    );
    let dst = TestSandbox::new();
    let thread = dst.quiescence.register();
    let schema = SchemaRegistry::new();
    let mut input = RestoreInput {
        schema_registry: &schema,
        clock_rebase: &dst.clocks,
        tasks: Some(&dst.tasks),
        mm: Some(&dst.mm),
        thread: Some(&thread),
        deferred: None,
        tables: &mut [],
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let restored =
        SnapshotEngine::restore_snapshot(&store, &id, RestoreOptions::resume(1), &mut input)
            .unwrap();
    let space = restored.restored_spaces[0].1;
    let file = restored.lazy_backing_files[0];
    assert_eq!(dst.mm.file_content_size(file).unwrap(), size);
    assert_eq!(
        read_bytes(&dst.mm, space, va + 2 * PAGE_SIZE_U64 - 1, 1),
        [0]
    );
    dst.mm.destroy_address_space(&thread, space).unwrap();
    dst.mm.destroy_file_content(&thread, file).unwrap();
    drop(dst.mm);
    assert_eq!(dst.pool.live_frames(), 0);
}

#[test]
fn restored_shared_anon_pin_backing_and_vma_identity() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x1200_0000u64;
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
    let mut page0 = vec![0u8; PAGE_SIZE];
    page0[..20].copy_from_slice(b"cuda-shared-page-000");
    let mut page1 = vec![0u8; PAGE_SIZE];
    page1[..20].copy_from_slice(b"cuda-shared-page-111");
    write_bytes(&src.mm, as_a, shared_va, &page0);
    write_bytes(&src.mm, as_a, shared_va + PAGE_SIZE_U64, &page1);
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let snap = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(801), HostArch::Arm64),
        &mut lineage,
    );

    let (dst, dst_thread, restored) =
        restore_sandbox(&store, &snap.manifest_id, RestoreOptions::resume(1));
    assert!(restored.lazy_backing_files.is_empty());
    let (ra, rb) = (restored.restored_spaces[0].1, restored.restored_spaces[1].1);
    assert_shared_anon_vma(&dst.mm, ra, shared_va, 2 * PAGE_SIZE_U64);
    assert_shared_anon_vma(&dst.mm, rb, shared_va, 2 * PAGE_SIZE_U64);

    let pinned = dst
        .mm
        .pin_backing(ra, shared_va, 2 * PAGE_SIZE_U64, true)
        .unwrap();
    let pinned_bytes = read_host_extent_run(pinned.extent);
    assert_eq!(pinned_bytes.len(), 2 * PAGE_SIZE);
    assert_eq!(&pinned_bytes[..PAGE_SIZE], page0.as_slice());
    assert_eq!(&pinned_bytes[PAGE_SIZE..], page1.as_slice());

    write_bytes(&dst.mm, rb, shared_va, b"sibling-dma-visible!");
    let updated = read_host_extent_run(pinned.extent);
    assert_eq!(&updated[..20], b"sibling-dma-visible!");
    drop(pinned);

    teardown_sandbox(dst, &dst_thread, &[ra, rb], &restored.lazy_backing_files);
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

#[test]
fn partly_resident_shared_anon_object_zeroes_and_shares_untouched_pages() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let va = 0x1400_0000u64;
    let oid = shared_anon_object_id(1);
    let mut page0 = vec![0u8; PAGE_SIZE];
    page0[..12].copy_from_slice(b"sparse-page0");
    let mut page2 = vec![0u8; PAGE_SIZE];
    page2[..12].copy_from_slice(b"sparse-page2");
    let b0 = store.put_data(&page0).unwrap().0;
    let b2 = store.put_data(&page2).unwrap().0;

    let writer = ExtentTreeWriter::new(store.as_ref(), ExtentTreeConfig::default()).unwrap();
    let (tree_root, _) = writer
        .apply_updates(
            None,
            &[
                ExtentUpdate::set(
                    oid,
                    0,
                    1,
                    ExtentBacking::Blob {
                        blob_id: b0,
                        blob_offset: 0,
                        len: PAGE_SIZE as u32,
                    },
                ),
                ExtentUpdate::set(
                    oid,
                    2,
                    1,
                    ExtentBacking::Blob {
                        blob_id: b2,
                        blob_offset: 0,
                        len: PAGE_SIZE as u32,
                    },
                ),
            ],
        )
        .unwrap();

    let vma = VmaSnapshotDesc {
        start: va,
        len: 3 * PAGE_SIZE_U64,
        prot: Prot::READ.union(Prot::WRITE).0,
        kind: MappingKind::Anonymous as u8,
        flags: MappingFlags::SHARED.union(MappingFlags::ANONYMOUS).0,
        file_object_id: Some(oid),
        file_offset: 0,
    };
    let manifest_id = commit_manifest_with_tree(
        &store,
        802,
        tree_root,
        vec![FileContentDesc {
            object_id: oid,
            size: 3 * PAGE_SIZE_U64,
        }],
        vec![
            MemorySpaceDesc {
                object_id: address_space_object_id(1),
                brk_start: 0,
                brk_current: 0,
                vmas: vec![vma],
            },
            MemorySpaceDesc {
                object_id: address_space_object_id(2),
                brk_start: 0,
                brk_current: 0,
                vmas: vec![vma],
            },
        ],
    );

    let (dst, thread, restored) = restore_sandbox(&store, &manifest_id, RestoreOptions::resume(1));
    let (ra, rb) = (restored.restored_spaces[0].1, restored.restored_spaces[1].1);

    assert_eq!(read_bytes(&dst.mm, ra, va, 12), b"sparse-page0");
    assert_eq!(
        read_bytes(&dst.mm, ra, va + PAGE_SIZE_U64, PAGE_SIZE),
        vec![0u8; PAGE_SIZE]
    );
    assert_eq!(
        read_bytes(&dst.mm, rb, va + PAGE_SIZE_U64, PAGE_SIZE),
        vec![0u8; PAGE_SIZE]
    );
    assert_eq!(
        read_bytes(&dst.mm, rb, va + 2 * PAGE_SIZE_U64, 12),
        b"sparse-page2"
    );

    write_bytes(&dst.mm, ra, va + PAGE_SIZE_U64, b"first-touch-shared");
    assert_eq!(
        read_bytes(&dst.mm, rb, va + PAGE_SIZE_U64, 18),
        b"first-touch-shared"
    );

    let pinned = dst.mm.pin_backing(rb, va, 3 * PAGE_SIZE_U64, true).unwrap();
    let host_bytes = read_host_extent_run(pinned.extent);
    assert_eq!(&host_bytes[..12], b"sparse-page0");
    assert_eq!(
        &host_bytes[PAGE_SIZE..PAGE_SIZE + 18],
        b"first-touch-shared"
    );
    assert_eq!(
        &host_bytes[2 * PAGE_SIZE..2 * PAGE_SIZE + 12],
        b"sparse-page2"
    );
    drop(pinned);

    teardown_sandbox(dst, &thread, &[ra, rb], &restored.lazy_backing_files);
}

#[test]
fn warm_preload_and_profile_recorder_for_shared_anon_restore() {
    let counting = Arc::new(CountingStore::new());
    let store: Arc<dyn BlobStore> = counting.clone();
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x1c00_0000u64;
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
    write_bytes(&src.mm, as_a, shared_va, b"warm-page-0");
    write_bytes(&src.mm, as_a, shared_va + PAGE_SIZE_U64, b"warm-page-1");
    write_bytes(&src.mm, as_a, shared_va + 2 * PAGE_SIZE_U64, b"cold-page-2");
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let snap = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(807), HostArch::Arm64),
        &mut lineage,
    );
    let shared_oid = snap.manifest.file_contents[0].object_id;

    counting.get_range_calls.store(0, Ordering::Relaxed);
    let mut r_opts = RestoreOptions::resume(1);
    r_opts.preload_profile = Some(BlobProfile::new(
        "shared-anon-prof",
        vec![LogicalPageRange::new(shared_oid, 0, 2)],
    ));
    r_opts.bulk_map_preloaded = true;
    r_opts.record_profile_key = Some("recorded-shared-anon".into());

    let (dst, dst_thread, restored) = restore_sandbox(&store, &snap.manifest_id, r_opts);
    assert_eq!(restored.preload_report.pages_preloaded, 2);
    assert!(restored.warm_cache.as_ref().unwrap().is_empty());
    assert_eq!(counting.get_range_calls.load(Ordering::Relaxed), 2);
    let recorded = restored.profile_recorder.as_ref().unwrap().snapshot();
    assert_eq!(
        recorded.entries,
        vec![LogicalPageRange::new(shared_oid, 0, 3)]
    );

    let (ra, rb) = (restored.restored_spaces[0].1, restored.restored_spaces[1].1);
    assert_eq!(read_bytes(&dst.mm, ra, shared_va, 11), b"warm-page-0");
    assert_eq!(
        read_bytes(&dst.mm, rb, shared_va + PAGE_SIZE_U64, 11),
        b"warm-page-1"
    );
    assert_eq!(
        read_bytes(&dst.mm, ra, shared_va + 2 * PAGE_SIZE_U64, 11),
        b"cold-page-2"
    );

    teardown_sandbox(dst, &dst_thread, &[ra, rb], &restored.lazy_backing_files);
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}
