#![forbid(unsafe_code)]

mod snapshot_common;

use core::sync::atomic::{AtomicBool, Ordering};
use rvisor_blob::{BlobId, BlobStore, IndexEnvelope, IndexKind, MemoryStore};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE};
use rvisor_kernel_core::Prot;
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_table::{QuiescenceDomain, TableSet};
use rvisor_kernel_task::{ClockRebase, StopTheWorldCoordinator, TaskTables};
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{
    BlobProfile, CaptureInput, CaptureOptions, CloneContext, CloneResetHook, LogicalPageRange,
    RestoreInput, RestoreOptions, SchemaRegistry, SnapshotEngine, SnapshotError, SnapshotLineage,
    address_space_object_id,
};
use snapshot_common::{MockPlatform, PAGE_SIZE_U64, page_pattern, rw_prot, test_host};
use std::sync::Arc;
use std::time::Duration;

// ===========================================================================
// Test 5: Same-Host In-Memory Fork + BlobProfile Recording & Repack Survival
// ===========================================================================

#[test]
fn in_memory_fork_zero_upload_and_blob_profile_repack_survival() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    let quiescence = QuiescenceDomain::new();
    let table_set = TableSet::new(Arc::clone(&quiescence));
    let tasks = TaskTables::new(Arc::clone(&quiescence)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new();
    let mm = MmManager::new(&table_set, Arc::clone(&pool), platform, MmConfig::default()).unwrap();
    let reg = quiescence.register();

    let as_h = mm.create_address_space(&reg).unwrap();
    let va = 0x4000_0000u64;
    let num_pages = 32u64;
    mm.mmap_anonymous(
        &reg,
        as_h,
        va,
        num_pages * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    for p in 0..num_pages {
        mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &page_pattern(3, p))
            .unwrap();
    }

    // 1. Same-host in-memory fork: ZERO blob hashing or uploads!
    let fork_res = SnapshotEngine::fork_in_memory(
        &mm,
        &tasks,
        &stw,
        &quiescence,
        &reg,
        None,
        &[(1, as_h)],
        &[],
        JobId::new(1, 500),
        Some("10.0.0.50".into()),
        Duration::from_secs(2),
        None,
        &[],
        |_| {},
    )
    .unwrap();
    assert_eq!(fork_res.blobs_written, 0);
    assert_eq!(fork_res.bytes_hashed, 0);
    assert_eq!(fork_res.shared_pages, num_pages as usize);
    assert_eq!(store.list(None).unwrap().len(), 0);

    // Parent and child diverge cleanly via CoW!
    let child_as = fork_res.child_spaces[0].1;
    let child_new = page_pattern(999, 0);
    mm.copy_out(child_as, va, &child_new).unwrap();
    let mut p_buf = [0u8; PAGE_SIZE];
    let mut c_buf = [0u8; PAGE_SIZE];
    mm.copy_in(as_h, va, &mut p_buf).unwrap();
    mm.copy_in(child_as, va, &mut c_buf).unwrap();
    assert_eq!(p_buf, page_pattern(3, 0));
    assert_eq!(c_buf, child_new);
    mm.destroy_address_space(&reg, child_as).unwrap();

    // 2. Capture initial delta snapshot, restore lazily with BlobProfileRecorder,
    //    touch a specific hot subset in custom first-touch order!
    let mut lineage = SnapshotLineage::new();
    let input = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &quiescence,
        clock_rebase: None,
        mm: Some(&mm),
        address_spaces: &[(1, as_h)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let snap1 = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 10), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();

    let hot_pages: [u64; 5] = [27, 4, 19, 0, 12];
    let profile = {
        let q2 = QuiescenceDomain::new();
        let ts2 = TableSet::new(Arc::clone(&q2));
        let mm2 = MmManager::new(
            &ts2,
            Arc::new(ExtentPool::new()),
            MockPlatform::new(),
            MmConfig::default(),
        )
        .unwrap();
        let reg2 = q2.register();
        let sr = SchemaRegistry::new();
        let clk = ClockRebase::new();
        let mut r_opts = RestoreOptions::resume(1);
        r_opts.fetch_unit_pages = 1; // record individual first-touch pages cleanly
        r_opts.record_profile_key = Some("fn:inference-warmup".into());
        let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
        let mut r_in = RestoreInput {
            schema_registry: &sr,
            clock_rebase: &clk,
            tasks: None,
            mm: Some(&mm2),
            thread: Some(&reg2),
            deferred: None,
            tables: &mut empty_tables,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let rest = SnapshotEngine::restore_snapshot(&store, &snap1.manifest_id, r_opts, &mut r_in)
            .unwrap();
        let ras = rest.restored_spaces[0].1;
        let mut buf = [0u8; PAGE_SIZE];
        for &hp in &hot_pages {
            mm2.copy_in(ras, va + hp * PAGE_SIZE_U64, &mut buf).unwrap();
            assert_eq!(buf, page_pattern(3, hp));
        }
        // Touch page 27 a second time — must NOT duplicate in profile!
        mm2.copy_in(ras, va + 27 * PAGE_SIZE_U64, &mut buf).unwrap();

        let prof = rest.profile_recorder.unwrap().snapshot();
        let _ = mm2.destroy_address_space(&reg2, ras);
        prof
    };

    assert_eq!(profile.profile_key, "fn:inference-warmup");
    let expected_entries: Vec<LogicalPageRange> = hot_pages
        .iter()
        .map(|&hp| LogicalPageRange::new(address_space_object_id(1), (va / PAGE_SIZE_U64) + hp, 1))
        .collect();
    assert_eq!(profile.entries, expected_entries);

    // Persist BlobProfile as IndexEnvelope(IndexKind::WorkingSetList) and verify envelope!
    let (prof_id, _) = profile.store_to(store.as_ref()).unwrap();
    let raw_prof = store.get(&prof_id).unwrap();
    let (kind, refs) = IndexEnvelope::parse_refs(&raw_prof).unwrap();
    assert_eq!(kind, IndexKind::WorkingSetList);
    assert!(
        refs.is_empty(),
        "logical BlobProfile must not pin old data blobs in envelope.refs"
    );
    let loaded_prof = BlobProfile::load_from(store.as_ref(), &prof_id).unwrap();
    assert_eq!(loaded_prof, profile);

    // 3. Repack into a Full snapshot laid out in BlobProfile first-touch order,
    //    then take a child Delta snapshot modifying page 27 -> verify BlobProfile
    //    survives BOTH repack AND child snapshot and serves warm preload with 0 on-demand reads!
    let mut full_opts = CaptureOptions::durable_full(JobId::new(1, 10), HostArch::Arm64);
    full_opts.layout_profile = Some(loaded_prof.clone());
    let repacked =
        SnapshotEngine::capture_snapshot(&input, &store, full_opts, &mut lineage, |_| {}).unwrap();

    // Verify hot pages sit contiguously at the front of the repacked Full snapshot's first data blob!
    let repacked_tree = rvisor_warden_snapshot::ExtentTreeReader::new(
        Arc::clone(&store),
        repacked.manifest.memory_tree_root.unwrap(),
    );
    let resolved_repacked = loaded_prof.resolve(&repacked_tree, usize::MAX).unwrap();
    assert_eq!(resolved_repacked.len(), hot_pages.len());
    let first_blob = resolved_repacked[0].blob_id;
    for (idx, r) in resolved_repacked.iter().enumerate() {
        assert_eq!(r.blob_id, first_blob);
        assert_eq!(r.blob_offset, (idx * PAGE_SIZE) as u32);
    }

    // Child delta modifying hot page 27: same BlobProfile still resolves cleanly!
    let updated_27 = page_pattern(888, 27);
    mm.copy_out(as_h, va + 27 * PAGE_SIZE_U64, &updated_27)
        .unwrap();
    let child_delta = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 10), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();

    // Restore child delta WITH BlobProfile warm preload -> warm pages hit cache with 0 on-demand blob reads!
    let q3 = QuiescenceDomain::new();
    let ts3 = TableSet::new(Arc::clone(&q3));
    let mm3 = MmManager::new(
        &ts3,
        Arc::new(ExtentPool::new()),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg3 = q3.register();
    let sr = SchemaRegistry::new();
    let clk = ClockRebase::new();
    let mut r_opts = RestoreOptions::resume(1);
    r_opts.preload_profile = Some(loaded_prof);
    let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
    let mut r_in = RestoreInput {
        schema_registry: &sr,
        clock_rebase: &clk,
        tasks: None,
        mm: Some(&mm3),
        thread: Some(&reg3),
        deferred: None,
        tables: &mut empty_tables,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let rest3 =
        SnapshotEngine::restore_snapshot(&store, &child_delta.manifest_id, r_opts, &mut r_in)
            .unwrap();
    assert_eq!(rest3.preload_report.pages_preloaded, hot_pages.len() as u64);

    let ras3 = rest3.restored_spaces[0].1;
    let mut buf = [0u8; PAGE_SIZE];
    for &hp in &hot_pages {
        mm3.copy_in(ras3, va + hp * PAGE_SIZE_U64, &mut buf)
            .unwrap();
        let exp = if hp == 27 {
            updated_27
        } else {
            page_pattern(3, hp)
        };
        assert_eq!(buf, exp);
    }
    let total_warm_hits: u64 = rest3
        .backings
        .iter()
        .map(|b| b.stats().warm_cache_hits)
        .sum();
    let total_ondemand_reads: u64 = rest3.backings.iter().map(|b| b.stats().blob_reads).sum();
    assert_eq!(
        rest3.preload_report.pages_bulk_mapped + total_warm_hits,
        hot_pages.len() as u64
    );
    assert_eq!(
        total_ondemand_reads, 0,
        "warm-preloaded pages must incur 0 on-demand BlobStore reads"
    );
    let _ = mm3.destroy_address_space(&reg3, ras3);
}

// ===========================================================================
// Test 11: Item #1 — Cross-sandbox `fork_in_memory` isolation for file-backed
//          & anonymous `MAP_SHARED` VMAs + partial-error cleanup (0 frame leaks)
// ===========================================================================

struct FailingCloneHook;

impl CloneResetHook for FailingCloneHook {
    fn name(&self) -> &str {
        "failing-clone-hook"
    }

    fn on_clone_reset(&self, _ctx: &CloneContext<'_>) -> Result<(), SnapshotError> {
        Err(SnapshotError::HookFailed {
            hook_name: "failing-clone-hook".into(),
            reason: "injected mid-fork failure".into(),
        })
    }
}

#[test]
fn fork_in_memory_isolates_shared_file_and_anon_mappings_and_cleans_up_on_error() {
    use rvisor_kernel_abi::mm::MAP_SHARED;
    use rvisor_kernel_table::Handle;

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

    let parent_as = mm.create_address_space(&reg).unwrap();
    let enum_fc = mm.create_file_content(&reg).unwrap();
    let unenum_fc = mm.create_file_content(&reg).unwrap();

    // Seed both FileContents with 4 pages each.
    for p in 0..4u64 {
        mm.write_file(enum_fc, p * PAGE_SIZE_U64, &page_pattern(10, p))
            .unwrap();
        mm.write_file(unenum_fc, p * PAGE_SIZE_U64, &page_pattern(20, p))
            .unwrap();
    }

    let va_file_shared = 0x1000_0000u64;
    let va_file_priv = 0x1100_0000u64;
    let va_unenum_shared = 0x1200_0000u64;
    let va_anon_shared = 0x1300_0000u64;
    let va_anon_shared_ro = 0x1400_0000u64;

    // 1. Enumerated file-backed MAP_SHARED VMA.
    mm.mmap_file(
        &reg,
        parent_as,
        va_file_shared,
        4 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_SHARED | MAP_FIXED,
        enum_fc,
        0,
    )
    .unwrap();

    // 2. Enumerated file-backed MAP_PRIVATE VMA with page 1 already CoW-broken.
    mm.mmap_file(
        &reg,
        parent_as,
        va_file_priv,
        4 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_FIXED,
        enum_fc,
        0,
    )
    .unwrap();
    let cow_priv_p1 = page_pattern(15, 1);
    mm.copy_out(parent_as, va_file_priv + PAGE_SIZE_U64, &cow_priv_p1)
        .unwrap();

    // 3. Unenumerated file-backed MAP_SHARED VMA (not passed in `parent_files`).
    mm.mmap_file(
        &reg,
        parent_as,
        va_unenum_shared,
        4 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_SHARED | MAP_FIXED,
        unenum_fc,
        0,
    )
    .unwrap();

    // 4. Anonymous MAP_SHARED VMA (RW) + read-only mprotected anonymous MAP_SHARED VMA.
    mm.mmap_anonymous(
        &reg,
        parent_as,
        va_anon_shared,
        4 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    for p in 0..4u64 {
        mm.copy_out(
            parent_as,
            va_anon_shared + p * PAGE_SIZE_U64,
            &page_pattern(30, p),
        )
        .unwrap();
    }
    mm.mmap_anonymous(
        &reg,
        parent_as,
        va_anon_shared_ro,
        2 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    mm.copy_out(parent_as, va_anon_shared_ro, &page_pattern(40, 0))
        .unwrap();
    mm.copy_out(
        parent_as,
        va_anon_shared_ro + PAGE_SIZE_U64,
        &page_pattern(40, 1),
    )
    .unwrap();
    mm.mprotect(
        &reg,
        parent_as,
        va_anon_shared_ro,
        2 * PAGE_SIZE_U64,
        Prot::READ,
    )
    .unwrap();

    // Fork into child sandbox.
    let forked = SnapshotEngine::fork_in_memory(
        &mm,
        &tasks,
        &stw,
        &q,
        &reg,
        None,
        &[(1, parent_as)],
        &[(1, enum_fc)],
        JobId::new(1, 701),
        None,
        Duration::from_secs(2),
        None,
        &[],
        |_| {},
    )
    .unwrap();
    assert_eq!(forked.blobs_written, 0);
    assert_eq!(forked.bytes_hashed, 0);
    let child_as = forked.child_spaces[0].1;
    let child_fc = forked.child_files[0].1;

    // Mutate EVERY writable mapping in child and verify parent sees ZERO child mutations!
    let child_f_mod = page_pattern(901, 0);
    let child_u_mod = page_pattern(902, 0);
    let child_a_mod = page_pattern(903, 0);
    mm.copy_out(child_as, va_file_shared, &child_f_mod).unwrap();
    mm.copy_out(child_as, va_unenum_shared, &child_u_mod)
        .unwrap();
    mm.copy_out(child_as, va_anon_shared, &child_a_mod).unwrap();

    // Also mutate `enum_fc` in parent (page 2) and verify child's MAP_SHARED & MAP_PRIVATE
    // file VMAs stay isolated at pre-fork contents!
    let parent_f_p2_mod = page_pattern(904, 2);
    mm.write_file(enum_fc, 2 * PAGE_SIZE_U64, &parent_f_p2_mod)
        .unwrap();

    let mut buf = [0u8; PAGE_SIZE];
    // Parent untouched by child's MAP_SHARED writes:
    mm.copy_in(parent_as, va_file_shared, &mut buf).unwrap();
    assert_eq!(
        buf,
        page_pattern(10, 0),
        "child file MAP_SHARED leaked to parent"
    );
    mm.copy_in(parent_as, va_unenum_shared, &mut buf).unwrap();
    assert_eq!(
        buf,
        page_pattern(20, 0),
        "child unenumerated file MAP_SHARED leaked to parent"
    );
    mm.copy_in(parent_as, va_anon_shared, &mut buf).unwrap();
    assert_eq!(
        buf,
        page_pattern(30, 0),
        "child anon MAP_SHARED leaked to parent"
    );

    // Child sees its own writes, preserved CoW-private page 1, RO anon shared data,
    // and is isolated from parent's post-fork write to `enum_fc` page 2!
    mm.copy_in(child_as, va_file_shared, &mut buf).unwrap();
    assert_eq!(buf, child_f_mod);
    mm.copy_in(child_as, va_unenum_shared, &mut buf).unwrap();
    assert_eq!(buf, child_u_mod);
    mm.copy_in(child_as, va_anon_shared, &mut buf).unwrap();
    assert_eq!(buf, child_a_mod);
    mm.copy_in(child_as, va_file_priv + PAGE_SIZE_U64, &mut buf)
        .unwrap();
    assert_eq!(buf, cow_priv_p1, "MAP_PRIVATE CoW page must survive rebind");
    mm.copy_in(child_as, va_file_priv + 2 * PAGE_SIZE_U64, &mut buf)
        .unwrap();
    assert_eq!(
        buf,
        page_pattern(10, 2),
        "parent post-fork FileContent write leaked into child MAP_PRIVATE VMA"
    );
    mm.copy_in(child_as, va_file_shared + 2 * PAGE_SIZE_U64, &mut buf)
        .unwrap();
    assert_eq!(
        buf,
        page_pattern(10, 2),
        "parent post-fork FileContent write leaked into child MAP_SHARED VMA"
    );
    mm.copy_in(child_as, va_anon_shared_ro, &mut buf).unwrap();
    assert_eq!(buf, page_pattern(40, 0));
    assert_eq!(
        mm.lookup_vma(child_as, va_anon_shared_ro)
            .unwrap()
            .unwrap()
            .prot,
        Prot::READ
    );

    // Tear down child cleanly.
    mm.destroy_address_space(&reg, child_as).unwrap();
    mm.destroy_file_content(&reg, child_fc).unwrap();

    // Verify partial-error cleanup leaks ZERO frames in BOTH failure modes:
    // (a) Invalid second AddressSpace handle mid-STW after first AS + FileContent succeeded.
    let frames_before_err = pool.live_frames();
    let mid_err = SnapshotEngine::fork_in_memory(
        &mm,
        &tasks,
        &stw,
        &q,
        &reg,
        None,
        &[(1, parent_as), (2, Handle::INVALID)],
        &[(1, enum_fc)],
        JobId::new(1, 702),
        None,
        Duration::from_secs(2),
        None,
        &[],
        |_| {},
    );
    assert!(mid_err.is_err());
    assert_eq!(
        pool.live_frames(),
        frames_before_err,
        "mid-STW fork error must clean up already-cloned child spaces and files"
    );

    // (b) Post-STW failing CloneResetHook after ALL child spaces & files were created.
    let fail_hook = FailingCloneHook;
    let hook_err = SnapshotEngine::fork_in_memory(
        &mm,
        &tasks,
        &stw,
        &q,
        &reg,
        None,
        &[(1, parent_as)],
        &[(1, enum_fc)],
        JobId::new(1, 703),
        None,
        Duration::from_secs(2),
        None,
        &[&fail_hook],
        |_| {},
    );
    assert!(matches!(hook_err, Err(SnapshotError::HookFailed { .. })));
    assert_eq!(
        pool.live_frames(),
        frames_before_err,
        "post-STW hook error must destroy all forked child spaces and files"
    );

    mm.destroy_address_space(&reg, parent_as).unwrap();
    mm.destroy_file_content(&reg, enum_fc).unwrap();
    mm.destroy_file_content(&reg, unenum_fc).unwrap();
    assert_eq!(
        pool.live_frames(),
        1,
        "only shared trampoline frame should remain"
    );
}

#[test]
fn fork_in_memory_keeps_sharing_between_child_spaces_but_not_with_parents() {
    use rvisor_kernel_abi::mm::MAP_SHARED;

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

    let va_anon = 0x1000_0000u64;
    let va_file_a = 0x1100_0000u64;
    let va_file_b = 0x1200_0000u64;
    let parent_a = mm.create_address_space(&reg).unwrap();
    let unlisted_fc = mm.create_file_content(&reg).unwrap();
    for p in 0..4u64 {
        mm.write_file(unlisted_fc, p * PAGE_SIZE_U64, &page_pattern(50, p))
            .unwrap();
    }
    mm.mmap_anonymous(
        &reg,
        parent_a,
        va_anon,
        4 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    mm.copy_out(parent_a, va_anon, &page_pattern(60, 0))
        .unwrap();
    // The same unlisted file mapped twice, the second VMA one page further into it.
    mm.mmap_file(
        &reg,
        parent_a,
        va_file_a,
        3 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_SHARED | MAP_FIXED,
        unlisted_fc,
        0,
    )
    .unwrap();
    mm.mmap_file(
        &reg,
        parent_a,
        va_file_b,
        3 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_SHARED | MAP_FIXED,
        unlisted_fc,
        PAGE_SIZE_U64,
    )
    .unwrap();
    // Guest fork: parent spaces A and B share the anonymous memory and the file.
    let parent_b = mm.fork_cow(&reg, parent_a).unwrap();
    let probe = page_pattern(61, 1);
    mm.copy_out(parent_b, va_anon + PAGE_SIZE_U64, &probe)
        .unwrap();
    let mut buf = [0u8; PAGE_SIZE];
    mm.copy_in(parent_a, va_anon + PAGE_SIZE_U64, &mut buf)
        .unwrap();
    assert_eq!(buf, probe, "precondition: parents share anon memory");
    let frames_before = pool.live_frames();

    let forked = SnapshotEngine::fork_in_memory(
        &mm,
        &tasks,
        &stw,
        &q,
        &reg,
        None,
        &[(1, parent_a), (2, parent_b)],
        &[],
        JobId::new(1, 704),
        None,
        Duration::from_secs(2),
        None,
        &[],
        |_| {},
    )
    .unwrap();
    let child_a = forked.child_spaces[0].1;
    let child_b = forked.child_spaces[1].1;

    mm.copy_in(child_b, va_anon + PAGE_SIZE_U64, &mut buf)
        .unwrap();
    assert_eq!(buf, probe, "child inherits shared anon contents");
    let anon_write = page_pattern(70, 0);
    mm.copy_out(child_a, va_anon, &anon_write).unwrap();
    mm.copy_in(child_b, va_anon, &mut buf).unwrap();
    assert_eq!(buf, anon_write, "A' anon write must be visible in B'");
    for parent in [parent_a, parent_b] {
        mm.copy_in(parent, va_anon, &mut buf).unwrap();
        assert_eq!(
            buf,
            page_pattern(60, 0),
            "child anon write leaked to parent"
        );
    }
    let unbacked_write = page_pattern(71, 3);
    mm.copy_out(child_b, va_anon + 3 * PAGE_SIZE_U64, &unbacked_write)
        .unwrap();
    mm.copy_in(child_a, va_anon + 3 * PAGE_SIZE_U64, &mut buf)
        .unwrap();
    assert_eq!(
        buf, unbacked_write,
        "never-touched shared page stays shared"
    );

    // File page 1 is page 1 of the first mapping and page 0 of the second.
    let file_write = page_pattern(72, 1);
    mm.copy_out(child_b, va_file_a + PAGE_SIZE_U64, &file_write)
        .unwrap();
    for va in [va_file_a + PAGE_SIZE_U64, va_file_b] {
        for child in [child_a, child_b] {
            mm.copy_in(child, va, &mut buf).unwrap();
            assert_eq!(
                buf, file_write,
                "child file write must reach every child mapping"
            );
        }
        for parent in [parent_a, parent_b] {
            mm.copy_in(parent, va, &mut buf).unwrap();
            assert_eq!(
                buf,
                page_pattern(50, 1),
                "child file write leaked to parent"
            );
        }
    }
    mm.copy_in(child_a, va_file_b + 2 * PAGE_SIZE_U64, &mut buf)
        .unwrap();
    assert_eq!(buf, page_pattern(50, 3));

    mm.destroy_address_space(&reg, child_a).unwrap();
    mm.destroy_address_space(&reg, child_b).unwrap();
    assert_eq!(
        pool.live_frames(),
        frames_before,
        "child copies of shared backings must be freed with the child spaces"
    );
    mm.destroy_address_space(&reg, parent_a).unwrap();
    mm.destroy_address_space(&reg, parent_b).unwrap();
    mm.destroy_file_content(&reg, unlisted_fc).unwrap();
    assert_eq!(
        pool.live_frames(),
        1,
        "only shared trampoline frame should remain"
    );
}

#[test]
fn discarding_zero_folded_pages_keeps_neighbouring_content() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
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
    let va = 0x7100_0000u64;
    let pages = 32u64;
    mm.mmap_anonymous(
        &reg,
        as_h,
        va,
        pages * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();

    // Fault-around backs every page; only these hold data, page 5 is written zero.
    let mut expected = vec![[0u8; PAGE_SIZE]; pages as usize];
    let write = |p: u64, bytes: [u8; PAGE_SIZE], expected: &mut Vec<[u8; PAGE_SIZE]>| {
        mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &bytes).unwrap();
        expected[p as usize] = bytes;
    };
    for p in [0, 3, 4, 15, 16, 31] {
        write(p, page_pattern(7, p), &mut expected);
    }
    write(5, [0u8; PAGE_SIZE], &mut expected);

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
    let check = |expected: &[[u8; PAGE_SIZE]]| {
        let mut buf = [0u8; PAGE_SIZE];
        for (p, want) in expected.iter().enumerate() {
            mm.copy_in(as_h, va + (p as u64) * PAGE_SIZE_U64, &mut buf)
                .unwrap();
            assert!(buf == *want, "page {p} changed by capture");
        }
    };

    let mut lineage = SnapshotLineage::new();
    let full = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_full(JobId::new(1, 40), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();
    assert_eq!(full.stats.zero_pages_folded, pages - 6);
    assert_eq!(full.stats.zero_pages_discarded, pages - 6);
    check(&expected);

    // Delta path: write into a discarded page and zero a data page next to one.
    write(1, page_pattern(8, 1), &mut expected);
    write(3, [0u8; PAGE_SIZE], &mut expected);
    write(4, page_pattern(8, 4), &mut expected);
    let delta = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 40), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();
    assert!(delta.stats.zero_pages_folded >= 1);
    assert!(delta.stats.zero_pages_discarded >= 1);
    check(&expected);

    mm.destroy_address_space(&reg, as_h).unwrap();
}

/// `BlobStore` whose first `put` runs a live `pwrite` into `fc`, racing the background commit.
struct PwriteOnFirstPut {
    inner: MemoryStore,
    mm: Arc<MmManager<MockPlatform>>,
    fc: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FileContent>,
    fired: AtomicBool,
}

impl BlobStore for PwriteOnFirstPut {
    fn put(
        &self,
        id: &BlobId,
        data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        if !self.fired.swap(true, Ordering::AcqRel) {
            self.mm.write_file(self.fc, 0, b"LIVE DATA").unwrap();
        }
        self.inner.put(id, data)
    }
    fn get(&self, id: &BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        self.inner.get(id)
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

/// A `pwrite` racing the commit to a clean zero `MAP_PRIVATE` file page reaches the live file
/// and not the snapshot (issue 347: the capture freezes the page, so the write copies it up).
#[test]
fn live_pwrite_to_clean_private_file_page_survives_capture() {
    let _h = test_host();
    for discard in [false, true] {
        let q = QuiescenceDomain::new();
        let ts = TableSet::new(Arc::clone(&q));
        let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
        let stw = StopTheWorldCoordinator::new();
        let mm = Arc::new(
            MmManager::new(
                &ts,
                Arc::new(ExtentPool::new()),
                MockPlatform::new(),
                MmConfig::default(),
            )
            .unwrap(),
        );
        let reg = q.register();
        let as_h = mm.create_address_space(&reg).unwrap();
        let fc = mm.create_file_content(&reg).unwrap();
        mm.write_file(fc, 0, &[0u8; PAGE_SIZE]).unwrap();
        let va = 0x7200_0000u64;
        mm.mmap_file(
            &reg,
            as_h,
            va,
            PAGE_SIZE_U64,
            rw_prot(),
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();
        let mut buf = [0u8; PAGE_SIZE];
        mm.copy_in(as_h, va, &mut buf).unwrap();

        let store: Arc<dyn BlobStore> = Arc::new(PwriteOnFirstPut {
            inner: MemoryStore::new(),
            mm: Arc::clone(&mm),
            fc,
            fired: AtomicBool::new(false),
        });
        let input = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &q,
            clock_rebase: None,
            mm: Some(&*mm),
            address_spaces: &[(1, as_h)],
            file_contents: &[],
            tables: &[],
            secrets_provider: None,
        };
        let mut options = CaptureOptions::durable_full(JobId::new(1, 41), HostArch::Arm64);
        options.discard_zero_pages = discard;
        let snap = SnapshotEngine::capture_snapshot(
            &input,
            &store,
            options,
            &mut SnapshotLineage::new(),
            |_| {},
        )
        .unwrap();
        let mut live = [0u8; 9];
        mm.read_file(fc, 0, &mut live).unwrap();
        assert_eq!(
            &live, b"LIVE DATA",
            "discard_zero_pages={discard}: live file write lost"
        );
        assert_eq!(
            snap.stats.zero_pages_discarded, 0,
            "file page must not be discarded"
        );
        let captured = rvisor_warden_snapshot::ExtentTreeReader::new(
            Arc::clone(&store),
            snap.manifest.memory_tree_root.unwrap(),
        )
        .read_page_bytes(address_space_object_id(1), va / PAGE_SIZE_U64)
        .unwrap();
        assert!(
            captured.is_none_or(|page| page.iter().all(|&b| b == 0)),
            "discard_zero_pages={discard}: the snapshot holds the page as it was at the stop"
        );
        mm.destroy_address_space(&reg, as_h).unwrap();
    }
}

// ===========================================================================
// Issue #347: clean MAP_PRIVATE file pages are point-in-time
// ===========================================================================

#[test]
fn pwrite_after_the_stop_does_not_reach_a_clean_private_file_page_in_the_snapshot() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let va = 0x5000_0000u64;
    let new_mm = |q: &Arc<QuiescenceDomain>| {
        let ts = TableSet::new(Arc::clone(q));
        MmManager::new(
            &ts,
            Arc::new(ExtentPool::new()),
            MockPlatform::new(),
            MmConfig::default(),
        )
        .unwrap()
    };
    let q = QuiescenceDomain::new();
    let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let mm = new_mm(&q);
    let reg = q.register();
    let as_h = mm.create_address_space(&reg).unwrap();
    let fc = mm.create_file_content(&reg).unwrap();
    mm.write_file(fc, 0, &[0u8; PAGE_SIZE]).unwrap();
    mm.mmap_file(
        &reg,
        as_h,
        va,
        PAGE_SIZE_U64,
        Prot::READ,
        MAP_PRIVATE | MAP_FIXED,
        fc,
        0,
    )
    .unwrap();
    let mut page = [0xFFu8; PAGE_SIZE];
    mm.copy_in(as_h, va, &mut page).unwrap();
    assert_eq!(page, [0u8; PAGE_SIZE]);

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
    let frozen = SnapshotEngine::prepare_snapshot_stw(
        &input,
        CaptureOptions::durable_full(JobId::new(1, 347), HostArch::Arm64),
        &SnapshotLineage::new(),
        |_| {},
    )
    .unwrap();
    // The guest runs again and writes the file before the commit reads the page.
    mm.write_file(fc, 0, b"LIVE DATA").unwrap();
    let committed = frozen.commit_to_store(&store).unwrap();

    mm.copy_in(as_h, va, &mut page).unwrap();
    assert_eq!(
        &page[..9],
        b"LIVE DATA",
        "a clean private page still sees later file writes"
    );

    let q2 = QuiescenceDomain::new();
    let mm2 = new_mm(&q2);
    let reg2 = q2.register();
    let sr = SchemaRegistry::new();
    let clk = ClockRebase::new();
    let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
    let mut r_in = RestoreInput {
        schema_registry: &sr,
        clock_rebase: &clk,
        tasks: None,
        mm: Some(&mm2),
        thread: Some(&reg2),
        deferred: None,
        tables: &mut empty_tables,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let restored = SnapshotEngine::restore_snapshot(
        &store,
        &committed.manifest_id,
        RestoreOptions::resume(1),
        &mut r_in,
    )
    .unwrap();
    mm2.copy_in(restored.restored_spaces[0].1, va, &mut page)
        .unwrap();
    assert_eq!(
        page, [0u8; PAGE_SIZE],
        "the snapshot holds the page as it was at the stop"
    );
}
