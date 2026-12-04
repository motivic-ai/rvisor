#![forbid(unsafe_code)]

//! Shared anonymous `MAP_SHARED` snapshot tests: manifest validation, error rollback, and I/O failures.

mod shared_anon_common;

use core::sync::atomic::Ordering;
use rvisor_blob::{BlobStore, MemoryStore};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_SHARED};
use rvisor_kernel_arch::arm64::Arm64;
use rvisor_kernel_core::Prot;
use rvisor_kernel_mm::{MappingFlags, MappingKind};
use rvisor_protocol::HostArch;
use rvisor_warden_snapshot::{
    BlobProfile, CaptureInput, CaptureOptions, FileContentDesc, LogicalPageRange, MemorySpaceDesc,
    RestoreInput, RestoreOptions, SchemaRegistry, SnapshotEngine, SnapshotError, SnapshotLineage,
    VmaSnapshotDesc, address_space_object_id, file_content_object_id, is_shared_anon_object_id,
    shared_anon_object_id,
};
use shared_anon_common::{
    CountingStore, FailingRebuilder, PAGE_SIZE_U64, TestSandbox,
    assert_restore_invalid_manifest_no_leaks, capture_spaces, commit_manifest_with_memory, job,
    teardown_sandbox, write_bytes,
};
use std::sync::Arc;

#[test]
fn restore_error_cleans_up_shared_anon_file_contents_without_leaks() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x6000_0000u64;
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
    write_bytes(&src.mm, as_a, shared_va, b"warm-shared-bytes");
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let cap = CaptureInput {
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
    let snap = SnapshotEngine::capture_snapshot(
        &cap,
        &store,
        CaptureOptions::durable_full(job(601), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();

    let shared_oid = snap.manifest.file_contents[0].object_id;
    let profile = BlobProfile::new(
        "shared-anon-warm",
        vec![LogicalPageRange::new(shared_oid, 0, 2)],
    );

    let dst = TestSandbox::new();
    let dst_thread = dst.quiescence.register();
    let schema = SchemaRegistry::new();
    let fail = FailingRebuilder;
    let mut r_opts = RestoreOptions::resume(1);
    r_opts.preload_profile = Some(profile);
    r_opts.bulk_map_preloaded = true;

    let mut r_in = RestoreInput {
        schema_registry: &schema,
        clock_rebase: &dst.clocks,
        tasks: Some(&dst.tasks),
        mm: Some(&dst.mm),
        thread: Some(&dst_thread),
        deferred: None,
        tables: &mut [],
        resource_rebuilders: &[&fail],
        identity_hook: None,
        clone_hooks: &[],
    };
    let err = SnapshotEngine::restore_snapshot(&store, &snap.manifest_id, r_opts, &mut r_in)
        .err()
        .expect("expected injected restore failure");
    assert!(matches!(err, SnapshotError::HookFailed { .. }));

    // RAII cleanup guard must have destroyed all restored spaces and shared-anon FileContents
    // without leaking any frames or double-destroying handles.
    drop(dst.mm);
    assert_eq!(dst.pool.live_frames(), 0);

    src.mm.destroy_address_space(&thread, as_b).unwrap();
    src.mm.destroy_address_space(&thread, as_a).unwrap();
    drop(src.mm);
    assert_eq!(src.pool.live_frames(), 0);
}

#[test]
fn restore_rejects_missing_shared_anon_file_object_id() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let valid_oid = shared_anon_object_id(1);
    let missing_oid = shared_anon_object_id(99);
    let manifest_id = commit_manifest_with_memory(
        &store,
        701,
        vec![FileContentDesc {
            object_id: valid_oid,
            size: PAGE_SIZE_U64,
        }],
        vec![
            MemorySpaceDesc {
                object_id: address_space_object_id(1),
                brk_start: 0,
                brk_current: 0,
                vmas: vec![VmaSnapshotDesc {
                    start: 0x1000_0000,
                    len: PAGE_SIZE_U64,
                    prot: Prot::READ.union(Prot::WRITE).0,
                    kind: MappingKind::Anonymous as u8,
                    flags: MappingFlags::SHARED.union(MappingFlags::ANONYMOUS).0,
                    file_object_id: Some(valid_oid),
                    file_offset: 0,
                }],
            },
            MemorySpaceDesc {
                object_id: address_space_object_id(2),
                brk_start: 0,
                brk_current: 0,
                vmas: vec![VmaSnapshotDesc {
                    start: 0x1000_0000,
                    len: PAGE_SIZE_U64,
                    prot: Prot::READ.union(Prot::WRITE).0,
                    kind: MappingKind::Anonymous as u8,
                    flags: MappingFlags::SHARED.union(MappingFlags::ANONYMOUS).0,
                    file_object_id: Some(missing_oid),
                    file_offset: 0,
                }],
            },
        ],
    );

    assert_restore_invalid_manifest_no_leaks(&store, &manifest_id);
}

#[test]
fn restore_rejects_non_shared_vma_referencing_shared_anon_object_id() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let shared_oid = shared_anon_object_id(1);
    let manifest_id = commit_manifest_with_memory(
        &store,
        702,
        vec![FileContentDesc {
            object_id: shared_oid,
            size: PAGE_SIZE_U64,
        }],
        vec![MemorySpaceDesc {
            object_id: address_space_object_id(1),
            brk_start: 0,
            brk_current: 0,
            vmas: vec![VmaSnapshotDesc {
                start: 0x1000_0000,
                len: PAGE_SIZE_U64,
                prot: Prot::READ.union(Prot::WRITE).0,
                kind: MappingKind::Anonymous as u8,
                // Private (non-MAP_SHARED) VMA referencing a shared_anon object_id.
                flags: MappingFlags::ANONYMOUS.0,
                file_object_id: Some(shared_oid),
                file_offset: 0,
            }],
        }],
    );

    assert_restore_invalid_manifest_no_leaks(&store, &manifest_id);
}

#[test]
fn restore_rejects_out_of_bounds_and_overflowing_shared_anon_vma() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let shared_oid = shared_anon_object_id(1);

    // Out-of-bounds: file_offset (1 page) + len (2 pages) > fc_desc.size (2 pages).
    let oob_manifest_id = commit_manifest_with_memory(
        &store,
        703,
        vec![FileContentDesc {
            object_id: shared_oid,
            size: 2 * PAGE_SIZE_U64,
        }],
        vec![MemorySpaceDesc {
            object_id: address_space_object_id(1),
            brk_start: 0,
            brk_current: 0,
            vmas: vec![VmaSnapshotDesc {
                start: 0x1000_0000,
                len: 2 * PAGE_SIZE_U64,
                prot: Prot::READ.union(Prot::WRITE).0,
                kind: MappingKind::Anonymous as u8,
                flags: MappingFlags::SHARED.union(MappingFlags::ANONYMOUS).0,
                file_object_id: Some(shared_oid),
                file_offset: PAGE_SIZE_U64,
            }],
        }],
    );
    assert_restore_invalid_manifest_no_leaks(&store, &oob_manifest_id);

    // Overflowing: file_offset (u64::MAX) + len (1 page) overflows u64.
    let overflow_manifest_id = commit_manifest_with_memory(
        &store,
        704,
        vec![FileContentDesc {
            object_id: shared_oid,
            size: 2 * PAGE_SIZE_U64,
        }],
        vec![MemorySpaceDesc {
            object_id: address_space_object_id(1),
            brk_start: 0,
            brk_current: 0,
            vmas: vec![VmaSnapshotDesc {
                start: 0x1000_0000,
                len: PAGE_SIZE_U64,
                prot: Prot::READ.union(Prot::WRITE).0,
                kind: MappingKind::Anonymous as u8,
                flags: MappingFlags::SHARED.union(MappingFlags::ANONYMOUS).0,
                file_object_id: Some(shared_oid),
                file_offset: u64::MAX,
            }],
        }],
    );
    assert_restore_invalid_manifest_no_leaks(&store, &overflow_manifest_id);
}

#[test]
fn restore_rejects_duplicate_file_content_object_id() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    // Duplicate shared_anon FileContentDesc object_id.
    let dup_shared_manifest_id = commit_manifest_with_memory(
        &store,
        705,
        vec![
            FileContentDesc {
                object_id: shared_anon_object_id(1),
                size: PAGE_SIZE_U64,
            },
            FileContentDesc {
                object_id: shared_anon_object_id(1),
                size: 2 * PAGE_SIZE_U64,
            },
        ],
        Vec::new(),
    );
    assert_restore_invalid_manifest_no_leaks(&store, &dup_shared_manifest_id);

    // Duplicate regular FileContentDesc object_id after a distinct entry.
    let dup_file_manifest_id = commit_manifest_with_memory(
        &store,
        706,
        vec![
            FileContentDesc {
                object_id: shared_anon_object_id(1),
                size: PAGE_SIZE_U64,
            },
            FileContentDesc {
                object_id: file_content_object_id(7),
                size: PAGE_SIZE_U64,
            },
            FileContentDesc {
                object_id: file_content_object_id(7),
                size: PAGE_SIZE_U64,
            },
        ],
        Vec::new(),
    );
    assert_restore_invalid_manifest_no_leaks(&store, &dup_file_manifest_id);
}

#[test]
fn restore_rejects_mixed_anonymous_and_file_vmas_for_shared_anon_object_id() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let shared_oid = shared_anon_object_id(1);
    let manifest_id = commit_manifest_with_memory(
        &store,
        707,
        vec![FileContentDesc {
            object_id: shared_oid,
            size: PAGE_SIZE_U64,
        }],
        vec![
            MemorySpaceDesc {
                object_id: address_space_object_id(1),
                brk_start: 0,
                brk_current: 0,
                vmas: vec![VmaSnapshotDesc {
                    start: 0x1000_0000,
                    len: PAGE_SIZE_U64,
                    prot: Prot::READ.union(Prot::WRITE).0,
                    kind: MappingKind::Anonymous as u8,
                    flags: MappingFlags::SHARED.union(MappingFlags::ANONYMOUS).0,
                    file_object_id: Some(shared_oid),
                    file_offset: 0,
                }],
            },
            MemorySpaceDesc {
                object_id: address_space_object_id(2),
                brk_start: 0,
                brk_current: 0,
                vmas: vec![VmaSnapshotDesc {
                    start: 0x1000_0000,
                    len: PAGE_SIZE_U64,
                    prot: Prot::READ.union(Prot::WRITE).0,
                    kind: MappingKind::File as u8,
                    flags: MappingFlags::SHARED.0,
                    file_object_id: Some(shared_oid),
                    file_offset: 0,
                }],
            },
        ],
    );
    assert_restore_invalid_manifest_no_leaks(&store, &manifest_id);
}

#[test]
fn restore_rejects_unreferenced_shared_anon_object_id() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let va_kept = 0x1d00_0000u64;
    let va_orphan = 0x1e00_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            va_kept,
            PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            va_orphan,
            PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&src.mm, as_a, va_kept, b"kept-shared-anon");
    write_bytes(&src.mm, as_a, va_orphan, b"orphan-shared-anon");

    let mut lineage = SnapshotLineage::new();
    let snap = capture_spaces(
        &src,
        &store,
        &[(1, as_a)],
        CaptureOptions::durable_full(job(809), HostArch::Arm64),
        &mut lineage,
    );
    assert_eq!(snap.manifest.file_contents.len(), 2);
    let orphan_oid = snap.manifest.file_contents[1].object_id;
    assert!(is_shared_anon_object_id(orphan_oid));

    // Drop every VMA that names `orphan_oid` while keeping its FileContentDesc.
    let mut altered = snap.manifest.clone();
    for space in &mut altered.memory_spaces {
        space.vmas.retain(|v| v.file_object_id != Some(orphan_oid));
    }
    let (altered_id, _) = altered.commit(store.as_ref()).unwrap();

    assert_restore_invalid_manifest_no_leaks(&store, &altered_id);
    teardown_sandbox(src, &thread, &[as_a], &[]);
}

#[test]
fn restore_shared_anon_extent_blob_read_error_releases_allocated_extent() {
    let counting = Arc::new(CountingStore::new());
    let store: Arc<dyn BlobStore> = counting.clone();
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x1f00_0000u64;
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
    write_bytes(&src.mm, as_a, shared_va, b"extent-page-0");
    write_bytes(&src.mm, as_a, shared_va + PAGE_SIZE_U64, b"extent-page-1");
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let snap = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(810), HostArch::Arm64),
        &mut lineage,
    );

    let expect_failed_restore = |short_on: u64, fail_on: u64, what: &str| -> SnapshotError {
        counting.get_range_calls.store(0, Ordering::Relaxed);
        counting
            .short_get_range_on
            .store(short_on, Ordering::Relaxed);
        counting.fail_get_range_on.store(fail_on, Ordering::Relaxed);

        let dst = TestSandbox::new();
        let dst_thread = dst.quiescence.register();
        let frames_before = dst.pool.live_frames();
        let schema = SchemaRegistry::new();
        let mut r_in = RestoreInput {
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
        let err = SnapshotEngine::restore_snapshot(
            &store,
            &snap.manifest_id,
            RestoreOptions::resume(1),
            &mut r_in,
        )
        .err()
        .unwrap_or_else(|| panic!("expected restore error on {what}"));
        assert_eq!(
            counting.get_range_calls.load(Ordering::Relaxed),
            1,
            "expected exactly one get_range call on {what}"
        );
        assert_eq!(
            dst.pool.live_frames(),
            frames_before,
            "allocated shared-anon extent must be released on {what}"
        );
        drop(dst.mm);
        assert_eq!(dst.pool.live_frames(), 0);
        err
    };

    // 1. Short blob read inside `restore_shared_anon_extent` after `alloc_extent`.
    let err = expect_failed_restore(1, 0, "short read");
    assert!(
        matches!(err, SnapshotError::InvalidExtentTree(_)),
        "expected InvalidExtentTree on short read, got {err:?}"
    );

    // 2. Store error inside `restore_shared_anon_extent` after `alloc_extent`.
    let err = expect_failed_restore(0, 1, "store error");
    assert!(
        matches!(err, SnapshotError::Blob(_)),
        "expected Blob error on failed read, got {err:?}"
    );

    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}
