#![forbid(unsafe_code)]

//! Issue #100 integration test for `BlobProfile` repack survival, parent-to-child inheritance,
//! and tenant isolation.
//!
//! For the reproducible release benchmarks, see `benches/delta_profile_bench.rs`:
//! `cargo bench -p rvisor-worker-pager --bench delta_profile_bench`.

#[allow(dead_code)]
#[path = "support/delta_profile.rs"]
mod support;

use std::sync::Arc;

use rvisor_blob::{BlobId, ExtentTree, LocalDirStore};
use rvisor_protocol::JobId;
use rvisor_worker_pager::{
    BlobProfile, BlobProfileKey, BlobProfileRecorder, CacheConfig, HotSetHintIndex, PagerCache,
    ProfileTrigger,
};

use support::*;

#[test]
fn blob_profile_survives_repack_inherits_to_child_and_isolates_tenants() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).unwrap());

    let total_size = 2 * 1024 * 1024usize;
    let mut mem = vec![0u8; total_size];
    fill_pseudo(&mut mem, 42);

    // Base full tree + 5 stacked deltas.
    let (mut delta_tree, _) =
        ExtentTree::write_full(store.as_ref(), &mem, 512 * 1024, &[]).unwrap();
    for step in 1u64..=5 {
        let off = (step * 128 * 1024) as usize;
        let mut patch = vec![0u8; 16 * 1024];
        fill_pseudo(&mut patch, 100 + step);
        mem[off..off + patch.len()].copy_from_slice(&patch);
        let (next, _) = delta_tree
            .write_delta(store.as_ref(), &[(off as u64, &patch)], None, 512 * 1024)
            .unwrap();
        delta_tree = next;
    }

    // Record a logical first-touch BlobProfile for Tenant 10, workload "fn:predict".
    let key = BlobProfileKey::new(delta_tree.root_blob(), "fn:predict", 10);
    let mut rec = BlobProfileRecorder::new(key.clone(), ProfileTrigger::FunctionBootToServed);
    rec.record_memory(0, 16 * 1024);
    rec.record_memory(256 * 1024, 16 * 1024);
    rec.record_memory(640 * 1024, 16 * 1024);
    rec.record_memory(256 * 1024, 16 * 1024); // duplicate ignored; order preserved
    let mut profile = rec.finish();
    assert_eq!(profile.ranges.len(), 3);
    assert_eq!(profile.entries_within_budget(32 * 1024).len(), 2);

    // Round-trip BlobProfile through BlobStore.
    let (prof_id, _) = profile.store_to(store.as_ref()).unwrap();
    let loaded = BlobProfile::load_from(store.as_ref(), &prof_id).unwrap();
    assert_eq!(loaded, profile);

    // Tenant isolation: refusing cross-tenant merge.
    let other_tenant_profile = BlobProfileRecorder::new(
        BlobProfileKey::new(delta_tree.root_blob(), "fn:predict", 99),
        ProfileTrigger::FunctionBootToServed,
    )
    .finish();
    assert!(profile.merge_refinement(&other_tenant_profile, 64).is_err());

    // Profile survives a full repack with profile-driven layout!
    let (repacked_tree, _) = ExtentTree::write_full(
        store.as_ref(),
        &mem,
        512 * 1024,
        &profile.memory_layout_order(),
    )
    .unwrap();
    let inherited = profile.inherit_for_child(repacked_tree.root_blob());
    let prefetch_ranges = inherited
        .resolve_memory_prefetch(&repacked_tree, None)
        .unwrap();
    assert!(!prefetch_ranges.is_empty());
    // Because profile-ordered repack packed all 3 hot ranges contiguously into ONE blob,
    // physical prefetch coalesces into a single blob!
    let unique_blobs: std::collections::HashSet<BlobId> =
        prefetch_ranges.iter().map(|p| p.blob_id).collect();
    assert_eq!(
        unique_blobs.len(),
        1,
        "profile-ordered full repack must pack all hot ranges contiguously"
    );

    // Build and materialize contiguous HotSetHintIndex on a second cold worker's PagerCache!
    let (hint_id, _hint) = HotSetHintIndex::build_and_store(
        store.as_ref(),
        store.as_ref(),
        delta_tree.root_blob(),
        &delta_tree,
        &profile,
        4 * 1024 * 1024,
    )
    .unwrap()
    .expect("non-empty hot set");
    let loaded_hint = HotSetHintIndex::load_from(store.as_ref(), &hint_id).unwrap();

    let worker2_cache = PagerCache::open(
        CacheConfig {
            max_cache_bytes: 32 * 1024 * 1024,
            ..CacheConfig::new(tmp.path().join("worker2-cache"))
        },
        store.clone(),
    )
    .unwrap();
    let materialized = loaded_hint
        .materialize_from_cache(&worker2_cache, JobId::new(1, 2))
        .unwrap();
    for r in &profile.ranges {
        let got = materialized.get(&r.offset).expect("hot range materialized");
        assert_eq!(
            got.as_slice(),
            &mem[r.offset as usize..(r.offset + r.len) as usize]
        );
    }

    // Hardening checks: validate_for, merge_refinement ordering + workload mismatch, OOB skip,
    // overlapping range dedupe, and malformed RVBP/RVHS rejection.
    loaded_hint
        .validate_for(delta_tree.root_blob(), 10, mem.len() as u64)
        .unwrap();
    assert!(
        loaded_hint
            .validate_for(delta_tree.root_blob(), 99, mem.len() as u64)
            .is_err(),
        "validate_for must reject cross-tenant access"
    );
    assert!(
        loaded_hint
            .validate_for(repacked_tree.root_blob(), 10, mem.len() as u64)
            .is_err(),
        "validate_for must reject mismatched target_snapshot"
    );
    assert!(
        loaded_hint
            .validate_for(delta_tree.root_blob(), 10, 4096)
            .is_err(),
        "validate_for must reject mapping beyond memory_size"
    );

    // merge_refinement puts intersection ranges FIRST in newer's order, and rejects mismatched workload.
    let mut rec2 = BlobProfileRecorder::new(
        BlobProfileKey::new(delta_tree.root_blob(), "fn:predict", 10),
        ProfileTrigger::FunctionBootToServed,
    );
    rec2.record_memory(512 * 1024, 16 * 1024); // newly discovered
    rec2.record_memory(640 * 1024, 16 * 1024); // intersection with original profile!
    let newer = rec2.finish();
    let mut refined = profile.clone();
    refined.merge_refinement(&newer, 64).unwrap();
    assert_eq!(
        refined.ranges[0].offset,
        640 * 1024,
        "intersection range must come first in merge_refinement"
    );
    assert_eq!(refined.ranges[1].offset, 512 * 1024);

    let wrong_workload = BlobProfileRecorder::new(
        BlobProfileKey::new(delta_tree.root_blob(), "fn:other", 10),
        ProfileTrigger::FunctionBootToServed,
    )
    .finish();
    assert!(refined.merge_refinement(&wrong_workload, 64).is_err());

    // Overlapping profile ranges in HotSetHintIndex::build_and_store must not duplicate bytes.
    let mut ov_rec = BlobProfileRecorder::new(
        BlobProfileKey::new(delta_tree.root_blob(), "fn:overlap", 10),
        ProfileTrigger::FunctionBootToServed,
    );
    ov_rec.record_memory(0, 8192);
    ov_rec.record_memory(4096, 8192); // overlaps [4096..8192), only [8192..12288) should be appended!
    let ov_prof = ov_rec.finish();
    let (_, ov_hint) = HotSetHintIndex::build_and_store(
        store.as_ref(),
        store.as_ref(),
        delta_tree.root_blob(),
        &delta_tree,
        &ov_prof,
        64 * 1024,
    )
    .unwrap()
    .expect("non-empty hot set");
    assert_eq!(
        ov_hint.total_hint_bytes, 12288,
        "overlapping intervals must be deduplicated without duplicating bytes"
    );

    // Malformed HotSetHintIndex claiming huge total_hint_bytes must fail before allocating!
    let mut forged = loaded_hint.clone();
    forged.total_hint_bytes = u32::MAX;
    assert!(
        forged
            .materialize_from_cache(&worker2_cache, JobId::new(1, 3))
            .is_err(),
        "materialize_from_cache must fail on total_hint_bytes mismatch before allocating"
    );
}
