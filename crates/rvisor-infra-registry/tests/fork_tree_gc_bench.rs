#![forbid(unsafe_code)]

//! Issue #100 fork-tree GC correctness and safety-invariant regression tests.
//!
//! The 3-way collection benchmark lives in `benches/fork_tree_gc_bench.rs`:
//! ```sh
//! cargo bench -p rvisor-infra-registry --bench fork_tree_gc_bench
//! ```

#[allow(dead_code)]
#[path = "support/fork_tree_gc.rs"]
mod fork_tree_gc;

use std::sync::Arc;

use fork_tree_gc::{TempDir, fill_bytes};
use rvisor_blob::{
    BlobId, BlobStore, DEFAULT_BLOB_CAP, ExtentTree, FamilyArenaStore, IndexEnvelope, IndexKind,
    LocalDirStore, SnapshotKind, SnapshotManifest, SnapshotMode, SnapshotParts,
};
use rvisor_infra_registry::{
    FamilyCollector, FamilyRegistry, InMemoryLiveRootSource, LocalStagingTier, ManualClock,
    ProfileHintKey, verify_reachable_closure,
};

#[test]
fn fork_tree_family_prefix_and_intra_family_staging_preserve_all_surviving_forks() {
    let tmp = TempDir::new("correctness");
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).unwrap());
    let shared = arena.shared_store();
    let clock = Arc::new(ManualClock::new(10_000));
    let fam_reg = Arc::new(FamilyRegistry::new(clock.clone()));

    let base_mem = fill_bytes(1, 512 * 1024);
    let (base_tree, _) =
        ExtentTree::write_full(shared.as_ref(), &base_mem, DEFAULT_BLOB_CAP, &[]).unwrap();
    let (fs_root, _) = shared
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![],
            b"fs".to_vec(),
        ))
        .unwrap();

    // Family 1 (ephemeral agent run): 16 forks, ALL dropped young -> O(1) prefix purge!
    let f1 = fam_reg.create_family(Some(fs_root));
    let ov1 = arena.overlay_store(f1).unwrap();
    let mut f1_snaps = Vec::new();
    for i in 0u64..16 {
        let patch = fill_bytes(100 + i, 8192);
        let (t, st) = base_tree
            .write_delta(
                ov1.as_ref(),
                &[((i % 8) * 4096, &patch)],
                None,
                DEFAULT_BLOB_CAP,
            )
            .unwrap();
        let m = SnapshotManifest {
            parts: SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY),
            mode: SnapshotMode::Delta,
            kind: SnapshotKind::Durable,
            family_id: Some(f1),
            parent_snapshot: f1_snaps.last().copied(),
            base_image: Some(fs_root),
            fs_root,
            memory_tree_root: Some(t.root_blob()),
            memory_size: 512 * 1024,
            gpu_tree_root: None,
            gpu_size: 0,
            schema_epoch: 1,
            arch: 1,
            created_unix_ms: 10_000,
        };
        let (mid, _) = m.store_to(ov1.as_ref()).unwrap();
        fam_reg
            .register_leased_snapshot(mid, Some(f1), 500, st.total_bytes_written())
            .unwrap();
        f1_snaps.push(mid);
    }

    // Family 2 (long-lived family): 16 forks, 14 expire, 2 survive -> intra-family sweep!
    let f2 = fam_reg.create_family(Some(fs_root));
    let ov2 = arena.overlay_store(f2).unwrap();
    let mut f2_survivors = Vec::new();
    let mut cur_t = base_tree.clone();
    for i in 0u64..16 {
        let patch = fill_bytes(500 + i, 8192);
        let (t, st) = cur_t
            .write_delta(
                ov2.as_ref(),
                &[((i % 16) * 8192, &patch)],
                None,
                DEFAULT_BLOB_CAP,
            )
            .unwrap();
        let m = SnapshotManifest {
            parts: SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY),
            mode: SnapshotMode::Delta,
            kind: SnapshotKind::Durable,
            family_id: Some(f2),
            parent_snapshot: None,
            base_image: Some(fs_root),
            fs_root,
            memory_tree_root: Some(t.root_blob()),
            memory_size: 512 * 1024,
            gpu_tree_root: None,
            gpu_size: 0,
            schema_epoch: 1,
            arch: 1,
            created_unix_ms: 10_000,
        };
        let (mid, _) = m.store_to(ov2.as_ref()).unwrap();
        if i == 7 || i == 15 {
            fam_reg
                .register_pinned_snapshot(mid, Some(f2), st.total_bytes_written())
                .unwrap();
            f2_survivors.push((mid, t.clone()));
        } else {
            fam_reg
                .register_leased_snapshot(mid, Some(f2), 500, st.total_bytes_written())
                .unwrap();
        }
        cur_t = t;
    }

    // Also test tenant-isolated BlobProfile hints in FamilyRegistry!
    let (prof_a, _) = shared
        .put_index(&IndexEnvelope::new(
            IndexKind::WorkingSetList,
            vec![],
            b"pa".to_vec(),
        ))
        .unwrap();
    let key_a = ProfileHintKey {
        target_blob: fs_root,
        workload_key: "fn:a".into(),
        tenant_id: 1,
    };
    let key_b = ProfileHintKey {
        target_blob: fs_root,
        workload_key: "fn:a".into(),
        tenant_id: 2,
    };
    fam_reg.put_profile_hint(key_a.clone(), prof_a, None, 1, 5000);
    assert!(fam_reg.get_profile_hint(&key_a).is_some());
    assert!(
        fam_reg.get_profile_hint(&key_b).is_none(),
        "Tenant 2 must never observe Tenant 1's BlobProfile hint"
    );

    // Advance clock well past both lease TTL (500ms) and filesystem mtimes.
    let future_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 10_000_000;
    clock.set(future_ms);

    let collector = FamilyCollector::new(
        Arc::clone(&fam_reg),
        Arc::clone(&arena),
        clock.clone(),
        100,
        0.20,
    )
    .unwrap();
    let report = collector.collect_direct().unwrap();
    assert_eq!(
        report.dead_families_purged, 1,
        "Family 1 must be prefix-purged"
    );
    assert_eq!(
        report.live_families_swept, 1,
        "Family 2 must be intra-family swept"
    );
    assert!(!arena.family_dir(f1).exists());
    assert!(arena.family_dir(f2).exists());
    assert!(report.blobs_deleted >= 20);
    // Global shared blobs (`fs_root` and `base_tree` root) MUST be completely untouched!
    assert!(shared.head(&fs_root).unwrap().is_some());
    assert!(shared.head(&base_tree.root_blob()).unwrap().is_some());

    // Every surviving fork in Family 2 MUST have zero dangling refs and intact bytes!
    let survivor_ids: Vec<BlobId> = f2_survivors.iter().map(|(id, _)| *id).collect();
    let dangling = verify_reachable_closure(ov2.as_ref(), &survivor_ids).unwrap();
    assert!(
        dangling.is_empty(),
        "surviving forks must have 0 dangling refs, got {dangling:?}"
    );

    // Now also verify intra-family staging-tier sweep preserves survivors while purging expired!
    let stg_dir = tmp.path().join("f2-staging");
    let f2_main = arena.family_store(f2).unwrap();
    let f2_stg = Arc::new(LocalDirStore::open(&stg_dir).unwrap());
    let tier = LocalStagingTier::new(f2_main, f2_stg);
    // Add one dead blob in f2_main to condemn & purge via staging.
    let (dead_in_f2, _) = arena
        .family_store(f2)
        .unwrap()
        .put_data(b"stale-delta")
        .unwrap();
    let r1 = collector.sweep_family_with_staging(f2, &tier, 100).unwrap();
    assert_eq!(r1.blobs_condemned_to_staging, 1);
    assert_eq!(r1.blobs_deleted, 0);
    // Advance clock past staging_grace_ms (100ms) -> Phase 2 purges dead_in_f2!
    clock.advance(200);
    let r2 = collector.sweep_family_with_staging(f2, &tier, 100).unwrap();
    assert_eq!(r2.blobs_deleted, 1);
    assert!(
        arena
            .family_store(f2)
            .unwrap()
            .head(&dead_in_f2)
            .unwrap()
            .is_none()
    );
    assert!(
        verify_reachable_closure(ov2.as_ref(), &survivor_ids)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn family_registry_and_collector_safety_invariants() {
    let tmp = TempDir::new("safety");
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).unwrap());
    let shared = arena.shared_store();
    let clock = Arc::new(ManualClock::new(10_000));
    let fam_reg = Arc::new(FamilyRegistry::new(clock.clone()));
    let live_jobs = Arc::new(InMemoryLiveRootSource::new());

    // NaN / out-of-range dead_share_threshold rejected cleanly.
    assert!(
        FamilyCollector::new(
            Arc::clone(&fam_reg),
            Arc::clone(&arena),
            clock.clone(),
            500,
            f64::NAN
        )
        .is_err()
    );
    assert!(
        FamilyCollector::new(
            Arc::clone(&fam_reg),
            Arc::clone(&arena),
            clock.clone(),
            500,
            0.0
        )
        .is_err()
    );

    let collector = FamilyCollector::new(
        Arc::clone(&fam_reg),
        Arc::clone(&arena),
        clock.clone(),
        500,
        0.20,
    )
    .unwrap()
    .with_live_roots(Arc::clone(&live_jobs) as Arc<dyn rvisor_infra_registry::LiveRootSource>);

    let (fs_root, _) = shared
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![],
            b"fs-shared".to_vec(),
        ))
        .unwrap();

    // 1. Brand-new empty family MUST survive collect_direct() within grace_period_ms (500 ms)!
    let f_new = fam_reg.create_family(Some(fs_root));
    let _ = arena.family_store(f_new).unwrap();
    clock.advance(400); // still within 500ms birth grace
    let r = collector.collect_direct().unwrap();
    assert_eq!(r.dead_families_purged, 0);
    assert!(arena.family_dir(f_new).exists());

    // After grace (> 500ms), empty family IS purged, and registering into it returns Err.
    clock.advance(200);
    let r = collector.collect_direct().unwrap();
    assert_eq!(r.dead_families_purged, 1);
    assert!(!arena.family_dir(f_new).exists());
    assert!(
        fam_reg
            .register_leased_snapshot(fs_root, Some(f_new), 1000, 0)
            .is_err()
    );

    // 2. Lease boundary <= vs >, monotonic renew, multi-pin refcounting, no pinned->unpinned downgrade!
    let f_pin = fam_reg.create_family(Some(fs_root));
    let f_pin_store = arena.family_store(f_pin).unwrap();
    let (snap_a, _) = f_pin_store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![fs_root],
            b"a".to_vec(),
        ))
        .unwrap();
    let (snap_b, _) = f_pin_store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![fs_root],
            b"b".to_vec(),
        ))
        .unwrap();
    fam_reg
        .register_pinned_snapshot(snap_a, Some(f_pin), 4096)
        .unwrap();
    fam_reg
        .register_pinned_snapshot(snap_a, Some(f_pin), 4096)
        .unwrap(); // pin_count = 2
    // Calling register_leased_snapshot must NOT downgrade pinned snap_a!
    fam_reg
        .register_leased_snapshot(snap_a, Some(f_pin), 10, 4096)
        .unwrap();
    // Dropping once decrements pin_count to 1 (still live!).
    assert!(fam_reg.drop_snapshot(&snap_a));
    clock.advance(5000);
    assert_eq!(fam_reg.expire_leases(), 0);
    assert!(fam_reg.family_live_roots(f_pin).contains(&snap_a));

    // Leased snap_b expires strictly at lease_expires_ms <= now; expired lease cannot be renewed.
    fam_reg
        .register_leased_snapshot(snap_b, Some(f_pin), 200, 4096)
        .unwrap();
    clock.advance(100);
    assert!(fam_reg.renew_snapshot_lease(&snap_b, 50)); // monotonic: keeps +100ms remaining
    clock.advance(100); // now == lease_expires_ms -> expired!
    assert!(!fam_reg.renew_snapshot_lease(&snap_b, 1000));
    assert_eq!(fam_reg.expire_leases(), 1);

    // 3. Active running job pins its family arena even after ALL snapshot leases expire + grace!
    let f_job = fam_reg.create_family(Some(fs_root));
    let f_job_store = arena.family_store(f_job).unwrap();
    let (job_snap, _) = f_job_store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![fs_root],
            b"job-snap".to_vec(),
        ))
        .unwrap();
    fam_reg
        .register_leased_snapshot(job_snap, Some(f_job), 100, 4096)
        .unwrap();
    let jid = rvisor_protocol::JobId::new(1, 777);
    live_jobs.set_job_manifest(jid, job_snap);
    clock.advance(10_000); // far past both TTL and 500ms grace
    let r = collector.collect_direct().unwrap();
    assert_eq!(
        r.dead_families_purged, 0,
        "family pinned by running job must NOT be prefix-deleted"
    );
    assert!(arena.family_dir(f_job).exists());
    // Once job exits, family can be purged cleanly!
    live_jobs.remove_job(jid);
    let r = collector.collect_direct().unwrap();
    assert_eq!(r.dead_families_purged, 1);
    assert!(!arena.family_dir(f_job).exists());

    // 4. Fail-closed intra-family mark: missing index blob in BOTH family & shared aborts sweep
    // without deleting any family data blobs!
    let f_fc = fam_reg.create_family(Some(fs_root));
    let f_fc_store = arena.family_store(f_fc).unwrap();
    let missing_idx = rvisor_blob::hash_index(b"missing-tree-node");
    let (live_m, _) = f_fc_store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![missing_idx],
            b"broken-live".to_vec(),
        ))
        .unwrap();
    let (dead_m, _) = f_fc_store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![],
            b"dead".to_vec(),
        ))
        .unwrap();
    let (data_b, _) = f_fc_store.put_data(b"precious-family-data").unwrap();
    fam_reg
        .register_pinned_snapshot(live_m, Some(f_fc), 1000)
        .unwrap();
    fam_reg
        .register_leased_snapshot(dead_m, Some(f_fc), 100, 9000)
        .unwrap();
    clock.advance(10_000);
    let r = collector.collect_direct().unwrap();
    assert_eq!(
        r.failed_families.iter().map(|f| f.0).collect::<Vec<_>>(),
        [f_fc],
        "intra-family mark MUST fail closed when a live index blob is missing from both family & shared"
    );
    assert_eq!(r.blobs_deleted, 0);
    assert!(
        f_fc_store.head(&data_b).unwrap().is_some(),
        "aborted fail-closed sweep must delete zero family data blobs"
    );
}
