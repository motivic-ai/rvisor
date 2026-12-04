#![forbid(unsafe_code)]

//! Cross-host pager cold-fetch & `BlobProfile` (`RVBP`) prefetch regression tests
//! (Hardware Item 4 / `#139` / `#229`).
//!
//! For the 3-trial `--release` benchmark, see `benches/cross_host_prefetch_bench.rs`:
//! `cargo bench -p rvisor-worker-pager --bench cross_host_prefetch_bench`.

#[allow(dead_code)]
#[path = "support/cross_host_prefetch.rs"]
mod support;

use std::sync::Arc;
use std::time::Duration;

use rvisor_blob::{BlobError, MockS3Server, S3Api, S3Config, S3RequestCounter, hash_index};
use rvisor_protocol::JobId;
use rvisor_worker_pager::{
    BlobProfile, BlobProfileKey, BlobProfileRecorder, HotSetHintIndex, PagerError,
    ProfileRecordingBlobStore, ProfileTrigger,
};

use support::*;

#[test]
fn cross_host_worker_a_records_profile_and_worker_b_prefetches_cold_cache() {
    let mock_s3 =
        MockS3Server::start_with_bucket("cross-host-smoke", false).expect("start MockS3Server");
    let base_cfg = S3Config::new(
        mock_s3.endpoint(),
        "us-east-1",
        "cross-host-smoke",
        "AKIAEXAMPLE",
        "SECRETEXAMPLE",
    );

    // 16 x 512 KiB = 8 MiB total, 16 x 256 KiB = 4 MiB working set across non-contiguous fetch
    // units in scattered blob order.
    let ws_order = [15, 0, 8, 3, 12, 1, 10, 5, 14, 2, 9, 6, 13, 4, 11, 7];
    let seed_s3 = open_s3_store(&base_cfg, Duration::ZERO, None);
    let workload =
        seed_multi_blob_workload(&seed_s3, 16, 512 * 1024, &ws_order, 256 * 1024, 0xC055_0001);

    // ------------------------------------------------------------------------
    // Worker A: cold execution recording BlobProfile (RVBP) + HotSetHintIndex
    //           and persisting them to the shared S3Store via PagerDaemon A.
    // ------------------------------------------------------------------------
    let worker_a_counter = Arc::new(S3RequestCounter::default());
    let worker_a_s3 = Arc::new(open_s3_store(
        &base_cfg,
        Duration::ZERO,
        Some(Arc::clone(&worker_a_counter)),
    ));
    let worker_a =
        WorkerDaemonGuard::start("worker-a", worker_a_s3, 4).expect("start Worker A daemon");
    let store_a = worker_a
        .connect_sandbox(JobId::new(10, 1), TENANT_A)
        .expect("connect Worker A sandbox");

    let recorder = ProfileRecordingBlobStore::for_function_boot(
        store_a,
        workload.target_blob,
        WORKLOAD_KEY,
        TENANT_A,
    )
    .with_memory_tree(&workload.tree);
    assert!(recorder.is_recording());

    let bytes_a = read_and_verify_ranges(
        &recorder,
        &workload.tree,
        &workload.truth,
        &workload.working_set,
    );
    assert_eq!(bytes_a, 4 * 1024 * 1024);

    let artifacts = recorder
        .finish_and_store_with_hot_set(recorder.inner(), &workload.tree, 4 * 1024 * 1024)
        .expect("Worker A persist BlobProfile + HotSetHintIndex to shared S3");
    assert!(!recorder.is_recording());
    assert_eq!(artifacts.profile.ranges.len(), workload.working_set.len());
    assert_eq!(artifacts.profile.key.tenant_id, TENANT_A);
    assert!(
        worker_a_counter.snapshot().get(S3Api::PutObject) > 0,
        "Worker A must have persisted RVBP profile blobs to S3"
    );

    // Verify Worker A's recorded profile is readable directly from shared S3.
    let s3_profile = BlobProfile::load_from(&seed_s3, &artifacts.profile_blob_id)
        .expect("load RVBP profile directly from S3");
    assert_eq!(s3_profile, artifacts.profile);

    // Explicitly shut down Worker A before starting Worker B to prove full cross-host independence.
    drop(recorder);
    drop(worker_a);

    // ------------------------------------------------------------------------
    // Worker B: brand-new empty cache dir + separate Unix socket, prefetches
    //           Worker A's RVBP profile and resolves the 4 MiB working set
    //           with ZERO post-prefetch S3 GetObject calls!
    // ------------------------------------------------------------------------
    let worker_b_counter = Arc::new(S3RequestCounter::default());
    let worker_b_s3 = Arc::new(open_s3_store(
        &base_cfg,
        Duration::ZERO,
        Some(Arc::clone(&worker_b_counter)),
    ));
    let worker_b =
        WorkerDaemonGuard::start("worker-b", worker_b_s3, 4).expect("start Worker B daemon");
    let store_b = worker_b
        .connect_sandbox(JobId::new(20, 1), TENANT_A)
        .expect("connect Worker B sandbox");

    let loaded_profile = BlobProfile::load_from(&store_b, &artifacts.profile_blob_id)
        .expect("Worker B load RVBP profile");
    assert_eq!(loaded_profile.key.tenant_id, TENANT_A);
    let enqueued = store_b
        .prefetch_blob_profile(&loaded_profile, &workload.tree, None)
        .expect("Worker B prefetch_blob_profile");
    assert_eq!(enqueued, workload.working_set.len());
    worker_b.daemon().wait_prefetch_idle();

    let s3_after_prefetch = worker_b_counter.snapshot();
    let cache_after_prefetch = worker_b.daemon().cache_stats();
    assert!(
        s3_after_prefetch.get(S3Api::GetObject) >= workload.working_set.len() as u64,
        "Worker B prefetch must have fetched working-set units from S3 (got {})",
        s3_after_prefetch.get(S3Api::GetObject)
    );

    // Post-prefetch resolve phase: read the full 4 MiB working set and verify every byte.
    let bytes_b = read_and_verify_ranges(
        &store_b,
        &workload.tree,
        &workload.truth,
        &workload.working_set,
    );
    assert_eq!(bytes_b, 4 * 1024 * 1024);

    let s3_resolve_delta = worker_b_counter.snapshot().since(&s3_after_prefetch);
    let cache_after_resolve = worker_b.daemon().cache_stats();
    assert_eq!(
        s3_resolve_delta.get(S3Api::GetObject),
        0,
        "Worker B post-prefetch resolve must issue 0 S3 GetObject calls (got {})",
        format_s3_counts(s3_resolve_delta)
    );
    assert_eq!(
        s3_resolve_delta.get(S3Api::HeadObject),
        0,
        "Worker B post-prefetch resolve must issue 0 S3 HeadObject calls"
    );
    assert_eq!(
        cache_after_resolve.cache_misses - cache_after_prefetch.cache_misses,
        0,
        "Worker B post-prefetch resolve must suffer 0 pager cache misses"
    );
    assert!(
        cache_after_resolve.cache_hits > cache_after_prefetch.cache_hits,
        "Worker B post-prefetch resolve must be served from local cache hits"
    );

    // ------------------------------------------------------------------------
    // Tenant isolation: TENANT_B cannot merge into or validate TENANT_A's
    //                   profile or hot-set hint.
    // ------------------------------------------------------------------------
    let tenant_b_profile = BlobProfileRecorder::new(
        BlobProfileKey::new(workload.target_blob, WORKLOAD_KEY, TENANT_B),
        ProfileTrigger::FunctionBootToServed,
    )
    .finish();
    let mut tenant_a_copy = loaded_profile.clone();
    assert!(
        matches!(
            tenant_a_copy.merge_refinement(&tenant_b_profile, 64),
            Err(PagerError::Unauthorized(_))
        ),
        "cross-tenant profile merge must be rejected with Unauthorized"
    );

    let hint_id = artifacts
        .hot_set_hint_blob_id
        .expect("hot set hint persisted");
    let loaded_hint = HotSetHintIndex::load_from(&seed_s3, &hint_id).expect("load HotSetHintIndex");
    loaded_hint
        .validate_for(workload.target_blob, TENANT_A, workload.truth.len() as u64)
        .expect("owning tenant validates hot-set hint");
    assert!(
        matches!(
            loaded_hint.validate_for(workload.target_blob, TENANT_B, workload.truth.len() as u64),
            Err(PagerError::Unauthorized(_))
        ),
        "cross-tenant hot-set hint validation must be rejected with Unauthorized"
    );
}

#[test]
fn cross_host_worker_b_recovers_cleanly_when_profile_missing_or_partial() {
    let mock_s3 =
        MockS3Server::start_with_bucket("cross-host-recover", false).expect("start MockS3Server");
    let base_cfg = S3Config::new(
        mock_s3.endpoint(),
        "us-east-1",
        "cross-host-recover",
        "AKIAEXAMPLE",
        "SECRETEXAMPLE",
    );

    let ws_order = [0, 3, 6, 9, 12, 15, 2, 5, 8, 11, 14, 1, 4, 7, 10, 13];
    let seed_s3 = open_s3_store(&base_cfg, Duration::ZERO, None);
    let workload =
        seed_multi_blob_workload(&seed_s3, 16, 512 * 1024, &ws_order, 256 * 1024, 0xC055_0002);

    // ------------------------------------------------------------------------
    // Case 1: Missing profile — Worker B gets NotFound for an absent profile
    //         ID and cleanly demand-fetches the full 4 MiB working set.
    // ------------------------------------------------------------------------
    let missing_counter = Arc::new(S3RequestCounter::default());
    let missing_s3 = Arc::new(open_s3_store(
        &base_cfg,
        Duration::ZERO,
        Some(Arc::clone(&missing_counter)),
    ));
    let worker_b_missing = WorkerDaemonGuard::start("worker-b-missing", missing_s3, 4)
        .expect("start Worker B (missing profile)");
    let store_missing = worker_b_missing
        .connect_sandbox(JobId::new(30, 1), TENANT_A)
        .expect("connect Worker B (missing profile)");

    let bogus_profile_id = hash_index(b"nonexistent-rvbp-profile-blob");
    let missing_err = BlobProfile::load_from(&store_missing, &bogus_profile_id)
        .expect_err("loading a missing profile must fail");
    assert!(
        matches!(missing_err, PagerError::Blob(BlobError::NotFound(_))),
        "loading a missing profile must return NotFound (got {missing_err:?})"
    );

    let before_demand = missing_counter.snapshot();
    let bytes = read_and_verify_ranges(
        &store_missing,
        &workload.tree,
        &workload.truth,
        &workload.working_set,
    );
    assert_eq!(bytes, 4 * 1024 * 1024);
    let demand_delta = missing_counter.snapshot().since(&before_demand);
    assert!(
        demand_delta.get(S3Api::GetObject) >= workload.working_set.len() as u64,
        "missing profile must fall back cleanly to on-demand S3 fetches"
    );

    drop(store_missing);
    drop(worker_b_missing);

    // ------------------------------------------------------------------------
    // Case 2: Partial profile — Worker A records only the first half of the
    //         working set. Worker B prefetches that half (0 S3 GetObject on
    //         the cached half) and demand-fetches the remaining half cleanly.
    // ------------------------------------------------------------------------
    let mid = workload.working_set.len() / 2;
    let first_half = &workload.working_set[..mid];
    let second_half = &workload.working_set[mid..];

    let worker_a_s3 = Arc::new(open_s3_store(&base_cfg, Duration::ZERO, None));
    let worker_a = WorkerDaemonGuard::start("worker-a-partial", worker_a_s3, 4)
        .expect("start Worker A (partial)");
    let store_a = worker_a
        .connect_sandbox(JobId::new(31, 1), TENANT_A)
        .expect("connect Worker A (partial)");
    let recorder = ProfileRecordingBlobStore::for_function_boot(
        store_a,
        workload.target_blob,
        WORKLOAD_KEY,
        TENANT_A,
    )
    .with_memory_tree(&workload.tree);
    read_and_verify_ranges(&recorder, &workload.tree, &workload.truth, first_half);
    let (partial_profile_id, partial_profile) = recorder
        .finish_and_store_profile()
        .expect("store partial profile");
    assert_eq!(partial_profile.ranges.len(), first_half.len());
    drop(recorder);
    drop(worker_a);

    let partial_counter = Arc::new(S3RequestCounter::default());
    let partial_s3 = Arc::new(open_s3_store(
        &base_cfg,
        Duration::ZERO,
        Some(Arc::clone(&partial_counter)),
    ));
    let worker_b_partial = WorkerDaemonGuard::start("worker-b-partial", partial_s3, 4)
        .expect("start Worker B (partial)");
    let store_partial = worker_b_partial
        .connect_sandbox(JobId::new(32, 1), TENANT_A)
        .expect("connect Worker B (partial)");

    let loaded_partial = BlobProfile::load_from(&store_partial, &partial_profile_id)
        .expect("load partial profile on Worker B");
    let enqueued = store_partial
        .prefetch_blob_profile(&loaded_partial, &workload.tree, None)
        .expect("prefetch partial profile");
    assert_eq!(enqueued, first_half.len());
    worker_b_partial.daemon().wait_prefetch_idle();

    // Prefetched half: 0 S3 GetObject calls.
    let s3_before_first = partial_counter.snapshot();
    read_and_verify_ranges(&store_partial, &workload.tree, &workload.truth, first_half);
    let s3_first_delta = partial_counter.snapshot().since(&s3_before_first);
    assert_eq!(
        s3_first_delta.get(S3Api::GetObject),
        0,
        "prefetched half must hit Worker B local cache with 0 S3 GetObject calls"
    );

    // Remaining half: demand-fetched cleanly from S3, all bytes verified.
    let s3_before_second = partial_counter.snapshot();
    read_and_verify_ranges(&store_partial, &workload.tree, &workload.truth, second_half);
    let s3_second_delta = partial_counter.snapshot().since(&s3_before_second);
    assert!(
        s3_second_delta.get(S3Api::GetObject) >= second_half.len() as u64,
        "unprefetched half must demand-fetch cleanly from S3 (got {})",
        s3_second_delta.get(S3Api::GetObject)
    );
}

// ============================================================================
// 2. Ignored --release 3-trial comparator benchmark (Local MockS3 & Remote S3)
// ============================================================================
