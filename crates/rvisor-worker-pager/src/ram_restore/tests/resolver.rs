use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobError, BlobId, BlobStore, DEFAULT_FETCH_UNIT, EXTENT_PAGE_SIZE, ExtentRun, ExtentSource,
    ExtentTree, ExtentTreeNode, MemoryStore,
};

use crate::client::ResolvedRange;
use crate::error::{ErrorCode, PagerError};
use crate::ram_restore::helpers::format_blob_id;
use crate::ram_restore::{
    BlobRangeSource, DEFAULT_RESOLVE_MAX_RETRY_DELAY, RamRestorePlan, RamRestoreResolver,
    RamRestoreRetryPolicy,
};

use super::{InMemorySource, MemoryRamRegion, RegionOp, build_sample_ram_image, pattern_bytes};

#[test]
fn partly_resident_plan_and_demand_faults_unit() {
    let unit = DEFAULT_FETCH_UNIT;
    let ram = build_sample_ram_image(unit);
    let store = Arc::new(MemoryStore::new());
    let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

    // Warm only unit 1 (middle unit) of the 3-unit run [2*unit, 5*unit).
    let multi_run = tree
        .all_runs()
        .into_iter()
        .find(|r| r.guest_offset == (2 * unit) as u64)
        .unwrap();
    let ExtentSource::Blob {
        blob_id: multi_blob,
        blob_offset: multi_boff,
    } = multi_run.source
    else {
        panic!("expected Blob");
    };
    assert_eq!(multi_boff, 0);

    let mut source = InMemorySource::new("partly", Arc::clone(&store), unit as u64);
    let query_calls = Arc::clone(&source.query_calls);
    let resolve_calls = Arc::clone(&source.resolve_calls);
    let fetches = Arc::clone(&source.fetches_per_unit);
    source.warm_unit(multi_blob, 1);

    let mut plan = RamRestorePlan::build(&tree, ram.len() as u64, &mut source).unwrap();
    assert_eq!(plan.resident_pieces(), 1);
    assert_eq!(plan.resident_bytes(), unit as u64);
    assert_eq!(plan.missing_bytes(), (32 * 1024 + 2 * unit) as u64);
    assert_eq!(
        plan.missing_ranges(),
        vec![
            (unit as u64, 32 * 1024),
            ((2 * unit) as u64, unit as u64),
            ((4 * unit) as u64, unit as u64),
        ]
    );
    assert_eq!(resolve_calls.load(Ordering::Relaxed), 0);
    assert_eq!(fetches.lock().unwrap().values().sum::<u64>(), 0);

    let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let applied = plan.apply_resident(&region).unwrap();
    assert_eq!(applied.bytes_mapped, unit as u64);
    assert_eq!(applied.bytes_filled, 0);
    assert_eq!(resolve_calls.load(Ordering::Relaxed), 0);
    assert_eq!(
        &region.image()[3 * unit..4 * unit],
        &ram[3 * unit..4 * unit]
    );

    let plan_queries = query_calls.load(Ordering::Relaxed);
    let resolver =
        RamRestoreResolver::from_plan(tree, &plan, source, Arc::clone(&region), 2).unwrap();

    // Fault one 4 KiB page inside missing unit 0 of the 3-unit run: brings in entire unit.
    resolver
        .on_missing((2 * unit + 8192) as u64, EXTENT_PAGE_SIZE)
        .unwrap();
    assert_eq!(resolve_calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        &region.image()[2 * unit..3 * unit],
        &ram[2 * unit..3 * unit]
    );
    // Unit 2 of the 3-unit run must still be untouched (zeros).
    assert!(region.image()[4 * unit..5 * unit].iter().all(|&b| b == 0));

    // Second fault in the same unit makes NO request.
    resolver
        .on_missing((2 * unit + 128 * 1024) as u64, EXTENT_PAGE_SIZE)
        .unwrap();
    assert_eq!(resolve_calls.load(Ordering::Relaxed), 1);

    // Fault remaining missing pieces via resolve_in_order.
    resolver
        .resolve_in_order(&[
            ((unit + 4096) as u64, EXTENT_PAGE_SIZE),
            ((4 * unit) as u64, EXTENT_PAGE_SIZE),
        ])
        .unwrap();

    assert_eq!(region.image(), ram);
    let c = resolver.counters();
    assert_eq!(c.resident_pieces_at_plan, 1);
    assert_eq!(c.resident_bytes_at_plan, unit as u64);
    assert_eq!(c.bytes_fetched_by_faults, plan.missing_bytes());
    assert_eq!(c.bytes_mapped, plan.resident_bytes() + plan.missing_bytes());
    assert_eq!(c.bytes_filled, 0);
    assert_eq!(c.faults_resolved, 3);
    assert_eq!(c.pager_requests, plan_queries + 3);
    // First-touch list was capped at max_first_touch = 2!
    assert_eq!(
        resolver.first_touch_order(),
        vec![
            ((2 * unit + 8192) as u64, EXTENT_PAGE_SIZE),
            ((unit + 4096) as u64, EXTENT_PAGE_SIZE),
        ]
    );
}

#[test]
fn concurrent_faults_same_unit_fetch_once_and_all_see_data() {
    let unit = 64 * 1024; // 64 KiB fetch unit for fast multi-unit test
    let ram = pattern_bytes(8 * unit, 9);
    let store = Arc::new(MemoryStore::new());
    let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

    let source = InMemorySource::new("conc", Arc::clone(&store), unit as u64)
        .with_resolve_delay(Duration::from_millis(5));
    let fetches = Arc::clone(&source.fetches_per_unit);
    let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));

    let (plan, resolver) =
        RamRestoreResolver::prepare(tree, ram.len() as u64, source, Arc::clone(&region), 64)
            .unwrap();
    assert_eq!(plan.missing_bytes(), ram.len() as u64);
    let resolver = Arc::new(resolver);

    let threads = 8usize;
    let barrier = Arc::new(Barrier::new(threads));
    let deadline = Instant::now() + Duration::from_secs(10);

    let handles: Vec<_> = (0..threads)
        .map(|tid| {
            let res = Arc::clone(&resolver);
            let reg = Arc::clone(&region);
            let bar = Arc::clone(&barrier);
            let expected = ram.clone();
            thread::spawn(move || {
                bar.wait();
                // First, all 8 threads collide on unit 0 at different offsets simultaneously.
                let off0 = ((tid * 4096) % unit) as u64;
                res.on_missing(off0, 4096).unwrap();
                assert!(Instant::now() < deadline, "wait exceeded bound");
                assert_eq!(
                    &reg.image()[off0 as usize..off0 as usize + 4096],
                    &expected[off0 as usize..off0 as usize + 4096]
                );

                // Then fault deterministic pseudo-random pages across all 8 units.
                let mut state = (tid as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                for step in 0..32u64 {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407 ^ step);
                    let page_idx = (state as usize) % (expected.len() / 4096);
                    let off = (page_idx * 4096) as u64;
                    res.on_missing(off, 4096).unwrap();
                    assert!(Instant::now() < deadline, "wait exceeded bound");
                    assert_eq!(
                        &reg.image()[off as usize..off as usize + 4096],
                        &expected[off as usize..off as usize + 4096]
                    );
                }
                // Cover every unit cleanly so the whole image is populated.
                for u in 0..8usize {
                    res.on_missing((u * unit) as u64, 4096).unwrap();
                }
            })
        })
        .collect();

    for h in handles {
        h.join().expect("worker thread panicked");
    }

    assert_eq!(region.image(), ram);
    let fetch_map = fetches.lock().unwrap();
    assert_eq!(fetch_map.len(), 8);
    for (&(_blob, u), &count) in fetch_map.iter() {
        assert_eq!(count, 1, "unit {u} was fetched {count} times instead of 1");
    }
    let c = resolver.counters();
    assert_eq!(c.bytes_fetched_by_faults, ram.len() as u64);
    assert!(c.total_blocked > Duration::ZERO);
}

#[test]
fn on_missing_splits_around_interior_in_place_island() {
    let unit = 64 * 1024usize;
    let ram = pattern_bytes(3 * unit, 21);
    let store = Arc::new(MemoryStore::new());
    let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();
    let ExtentSource::Blob { blob_id, .. } = tree.all_runs()[0].source else {
        panic!("expected Blob run");
    };

    // Warm unit 1 (middle) at plan time; unit 0 and unit 2 are missing.
    // Wrap a source that returns the full [0, 3*unit) span when unit 0 is faulted
    // (simulating a source that brings in unit 0 and unit 2 together with unit 1).
    struct WideSpanSource {
        inner: InMemorySource,
        blob_id: BlobId,
    }
    impl BlobRangeSource for WideSpanSource {
        fn query_present(
            &mut self,
            blob_id: BlobId,
            offset: u64,
            len: u64,
        ) -> Result<Option<ResolvedRange>, PagerError> {
            self.inner.query_present(blob_id, offset, len)
        }
        fn resolve_range(
            &mut self,
            blob_id: BlobId,
            offset: u64,
            len: u64,
        ) -> Result<ResolvedRange, PagerError> {
            if blob_id == self.blob_id {
                // Warm unit 2 as well so coalesced span covers [0, 3*unit).
                self.inner.warm_unit(blob_id, 2);
            }
            self.inner.resolve_range(blob_id, offset, len)
        }
    }

    let mut base = InMemorySource::new("interior-island", Arc::clone(&store), unit as u64)
        .with_coalesced_resolve_span();
    base.warm_unit(blob_id, 1);
    let source = WideSpanSource {
        inner: base,
        blob_id,
    };

    let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let (plan, resolver) =
        RamRestoreResolver::prepare(tree, ram.len() as u64, source, Arc::clone(&region), 16)
            .unwrap();
    assert_eq!(plan.resident_bytes(), unit as u64);

    // Guest modifies the already-in-place middle unit.
    let dirty_mid = vec![0xDDu8; unit];
    region.write_guest_bytes(unit, &dirty_mid);
    let ops_before = region.ops().len();
    let c_before = resolver.counters();

    resolver.on_missing(0, EXTENT_PAGE_SIZE).unwrap();

    let img = region.image();
    assert_eq!(&img[0..unit], &ram[0..unit]);
    assert_eq!(&img[unit..2 * unit], &dirty_mid[..]);
    assert_eq!(&img[2 * unit..3 * unit], &ram[2 * unit..3 * unit]);
    assert_eq!(
        &region.ops()[ops_before..],
        &[
            RegionOp::MapPiece {
                image_offset: 0,
                file_offset: 0,
                len: unit as u64,
            },
            RegionOp::MapPiece {
                image_offset: (2 * unit) as u64,
                file_offset: (2 * unit) as u64,
                len: unit as u64,
            },
        ]
    );
    let c_after = resolver.counters();
    let delta_applied = (c_after.bytes_mapped - c_before.bytes_mapped)
        + (c_after.bytes_filled - c_before.bytes_filled);
    let delta_fetched = c_after.bytes_fetched_by_faults - c_before.bytes_fetched_by_faults;
    assert_eq!(delta_fetched, (2 * unit) as u64);
    assert_eq!(delta_applied, delta_fetched);
}

#[test]
fn single_on_missing_spans_multiple_units_multiple_runs_and_zero_gap() {
    let unit = 64 * 1024usize;
    let store = Arc::new(MemoryStore::new());

    // Blob 1: 128 KiB (2 fetch units) -> Run 1 at guest [0..128K)
    let b1_data = pattern_bytes(2 * unit, 51);
    let (b1, _) = store.put_data(&b1_data).unwrap();
    // Blob 2: 64 KiB -> Run 2 at guest [128K..160K) (immediately adjacent to Run 1!), blob_offset = 16K
    let b2_data = pattern_bytes(unit, 52);
    let (b2, _) = store.put_data(&b2_data).unwrap();
    // Zero gap: guest [160K..224K) (64 KiB)
    // Blob 3: 64 KiB -> Run 3 at guest [224K..288K), blob_offset = 0
    let b3_data = pattern_bytes(unit, 53);
    let (b3, _) = store.put_data(&b3_data).unwrap();
    // Trailing zero: guest [288K..320K)

    let ram_len = 320 * 1024usize;
    let leaf = ExtentTreeNode::Leaf {
        bucket_index: 0,
        runs: vec![
            ExtentRun {
                guest_offset: 0,
                len: (2 * unit) as u64,
                source: ExtentSource::Blob {
                    blob_id: b1,
                    blob_offset: 0,
                },
            },
            ExtentRun {
                guest_offset: (2 * unit) as u64,
                len: 32 * 1024,
                source: ExtentSource::Blob {
                    blob_id: b2,
                    blob_offset: 16 * 1024,
                },
            },
            ExtentRun {
                guest_offset: 224 * 1024,
                len: unit as u64,
                source: ExtentSource::Blob {
                    blob_id: b3,
                    blob_offset: 0,
                },
            },
        ],
    };
    let (root, _) = store.put_index(&leaf.to_envelope().unwrap()).unwrap();
    let tree = ExtentTree::load(store.as_ref(), root, ram_len as u64).unwrap();

    let mut expected = vec![0u8; ram_len];
    expected[0..2 * unit].copy_from_slice(&b1_data);
    expected[2 * unit..2 * unit + 32 * 1024].copy_from_slice(&b2_data[16 * 1024..48 * 1024]);
    expected[224 * 1024..288 * 1024].copy_from_slice(&b3_data);

    let source = InMemorySource::new("multi-span", Arc::clone(&store), unit as u64);
    let region = Arc::new(MemoryRamRegion::new(ram_len, EXTENT_PAGE_SIZE));
    let (_plan, resolver) =
        RamRestoreResolver::prepare(tree, ram_len as u64, source, Arc::clone(&region), 8).unwrap();

    // One single on_missing spanning unit 0 + unit 1 of Run 1, adjacent Run 2, the zero gap,
    // and into Run 3.
    resolver.on_missing(4096, 260 * 1024).unwrap();

    assert_eq!(region.image(), expected);
    let c = resolver.counters();
    assert_eq!(c.faults_resolved, 1);
    assert_eq!(resolver.first_touch_order(), vec![(4096, 260 * 1024)]);
    let expected_data_bytes = (2 * unit + 32 * 1024 + unit) as u64;
    assert_eq!(c.bytes_fetched_by_faults, expected_data_bytes);
    assert_eq!(c.bytes_mapped + c.bytes_filled, expected_data_bytes);
}

#[test]
fn mid_fault_source_and_region_errors_then_clean_retry() {
    let unit = 64 * 1024usize;
    let ram = pattern_bytes(2 * unit, 61);
    let store = Arc::new(MemoryStore::new());
    let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

    // --- Subcase A: Source fails mid-fault (on 2nd resolve_range call) ---
    struct FailOnceOnCallSource {
        inner: InMemorySource,
        fail_on_resolve_call: Option<u64>,
        calls: u64,
    }
    impl BlobRangeSource for FailOnceOnCallSource {
        fn query_present(
            &mut self,
            blob_id: BlobId,
            offset: u64,
            len: u64,
        ) -> Result<Option<ResolvedRange>, PagerError> {
            self.inner.query_present(blob_id, offset, len)
        }
        fn resolve_range(
            &mut self,
            blob_id: BlobId,
            offset: u64,
            len: u64,
        ) -> Result<ResolvedRange, PagerError> {
            self.calls += 1;
            if self.fail_on_resolve_call == Some(self.calls) {
                self.fail_on_resolve_call = None;
                return Err(PagerError::Io(io::Error::other("injected source failure")));
            }
            // Return at most one fetch unit per resolve_range so a 2-unit fault makes 2 calls.
            let capped = len.min(self.inner.unit_bytes - (offset % self.inner.unit_bytes));
            self.inner.resolve_range(blob_id, offset, capped)
        }
    }

    // Wait: on_missing requests [req_blob_start..req_blob_end) for the whole run (2 units),
    // so use two distinct 1-unit runs so on_missing makes two separate resolve_range calls!
    let b1_data = pattern_bytes(unit, 62);
    let b2_data = pattern_bytes(unit, 63);
    let (b1, _) = store.put_data(&b1_data).unwrap();
    let (b2, _) = store.put_data(&b2_data).unwrap();
    let two_run_leaf = ExtentTreeNode::Leaf {
        bucket_index: 0,
        runs: vec![
            ExtentRun {
                guest_offset: 0,
                len: unit as u64,
                source: ExtentSource::Blob {
                    blob_id: b1,
                    blob_offset: 0,
                },
            },
            ExtentRun {
                guest_offset: unit as u64,
                len: unit as u64,
                source: ExtentSource::Blob {
                    blob_id: b2,
                    blob_offset: 0,
                },
            },
        ],
    };
    let (two_root, _) = store
        .put_index(&two_run_leaf.to_envelope().unwrap())
        .unwrap();
    let two_tree = ExtentTree::load(store.as_ref(), two_root, (2 * unit) as u64).unwrap();

    let src_a = FailOnceOnCallSource {
        inner: InMemorySource::new("mid-src-err", Arc::clone(&store), unit as u64),
        fail_on_resolve_call: Some(2),
        calls: 0,
    };
    let reg_a = Arc::new(MemoryRamRegion::new(2 * unit, EXTENT_PAGE_SIZE));
    let (_plan_a, res_a) = RamRestoreResolver::prepare(
        two_tree.clone(),
        (2 * unit) as u64,
        src_a,
        Arc::clone(&reg_a),
        8,
    )
    .unwrap();

    let err = res_a.on_missing(0, (2 * unit) as u64).unwrap_err();
    assert!(matches!(err, PagerError::Io(_)));
    // Run 1 succeeded and is in place; run 2 is still zeros; fault did not finish.
    assert_eq!(&reg_a.image()[0..unit], &b1_data[..]);
    assert!(reg_a.image()[unit..2 * unit].iter().all(|&b| b == 0));
    let ca = res_a.counters();
    assert_eq!(ca.faults_resolved, 0);
    assert_eq!(ca.bytes_fetched_by_faults, unit as u64);
    assert_eq!(ca.bytes_mapped, unit as u64);
    assert!(res_a.first_touch_order().is_empty());

    // Modify a page in run 1 to verify clean retry does NOT re-apply or overwrite run 1.
    let guest_mod = vec![0xABu8; 4096];
    reg_a.write_guest_bytes(0, &guest_mod);
    let ops_before_retry = reg_a.ops().len();
    res_a.on_missing(0, (2 * unit) as u64).unwrap();
    assert_eq!(&reg_a.image()[0..4096], &guest_mod[..]);
    assert_eq!(&reg_a.image()[unit..2 * unit], &b2_data[..]);
    assert_eq!(reg_a.ops().len(), ops_before_retry + 1);
    let ca2 = res_a.counters();
    assert_eq!(ca2.faults_resolved, 1);
    assert_eq!(ca2.bytes_fetched_by_faults, (2 * unit) as u64);
    assert_eq!(ca2.bytes_mapped, (2 * unit) as u64);

    // --- Subcase B: Region fails mid-fault (on 2nd map_piece call) ---
    let src_b = InMemorySource::new("mid-reg-err", Arc::clone(&store), unit as u64);
    let reg_b = Arc::new(MemoryRamRegion::new(2 * unit, EXTENT_PAGE_SIZE));
    let (_plan_b, res_b) =
        RamRestoreResolver::prepare(two_tree, (2 * unit) as u64, src_b, Arc::clone(&reg_b), 8)
            .unwrap();
    reg_b.fail_after(1); // Run 1 succeeds, run 2 fails in map_piece.

    let err = res_b.on_missing(0, (2 * unit) as u64).unwrap_err();
    assert!(matches!(err, PagerError::Io(_)));
    assert_eq!(&reg_b.image()[0..unit], &b1_data[..]);
    assert!(reg_b.image()[unit..2 * unit].iter().all(|&b| b == 0));
    let cb = res_b.counters();
    assert_eq!(cb.faults_resolved, 0);
    assert_eq!(cb.bytes_fetched_by_faults, unit as u64);
    assert_eq!(cb.bytes_mapped, unit as u64);

    // Clean retry must apply ONLY run 2 (proving run 2 was NOT inserted into in_place on Err).
    let ops_before_retry_b = reg_b.ops().len();
    res_b.on_missing(0, (2 * unit) as u64).unwrap();
    assert_eq!(&reg_b.image()[0..unit], &b1_data[..]);
    assert_eq!(&reg_b.image()[unit..2 * unit], &b2_data[..]);
    assert_eq!(reg_b.ops().len(), ops_before_retry_b + 1);
    let cb2 = res_b.counters();
    assert_eq!(cb2.faults_resolved, 1);
    assert_eq!(cb2.bytes_fetched_by_faults, (2 * unit) as u64);
    assert_eq!(cb2.bytes_mapped, (2 * unit) as u64);

    // --- Subcase C: Region fails on the very first unit, then retry succeeds ---
    let src_c = InMemorySource::new("first-reg-err", Arc::clone(&store), unit as u64);
    let reg_c = Arc::new(MemoryRamRegion::new(2 * unit, EXTENT_PAGE_SIZE));
    let (_plan_c, res_c) =
        RamRestoreResolver::prepare(tree, (2 * unit) as u64, src_c, Arc::clone(&reg_c), 8).unwrap();
    reg_c.fail_after(0);
    assert!(matches!(res_c.on_missing(0, 4096), Err(PagerError::Io(_))));
    assert_eq!(res_c.counters().retries, 0);
    assert!(reg_c.image().iter().all(|&b| b == 0));
    res_c.on_missing(0, 4096).unwrap();
    assert_eq!(&reg_c.image()[0..unit], &ram[0..unit]);

    // --- Subcase D: Region `fill` fails (unaligned on 16 KiB host page): NOT retried ---
    let fill_ram = pattern_bytes(12 * 1024, 65);
    let (fill_tree, _) = ExtentTree::write_full(store.as_ref(), &fill_ram, 64 * 1024, &[]).unwrap();
    let src_d = InMemorySource::new("fill-reg-err", Arc::clone(&store), unit as u64);
    let resolve_calls_d = Arc::clone(&src_d.resolve_calls);
    let reg_d = Arc::new(MemoryRamRegion::new(fill_ram.len(), 16 * 1024));
    let (_plan_d, res_d) = RamRestoreResolver::prepare(
        fill_tree,
        fill_ram.len() as u64,
        src_d,
        Arc::clone(&reg_d),
        8,
    )
    .unwrap();
    reg_d.fail_after(0);
    assert!(matches!(res_d.on_missing(0, 4096), Err(PagerError::Io(_))));
    assert_eq!(res_d.counters().retries, 0);
    assert_eq!(resolve_calls_d.load(Ordering::Relaxed), 1);
    assert!(reg_d.image().iter().all(|&b| b == 0));
    res_d.on_missing(0, 4096).unwrap();
    assert_eq!(reg_d.image(), fill_ram);
}

#[test]
fn retryable_fetch_error_recovers_after_n_failures() {
    let unit = 64 * 1024usize;
    let ram = pattern_bytes(2 * unit, 101);
    let store = Arc::new(MemoryStore::new());
    let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

    struct FailNTimesSource {
        inner: InMemorySource,
        remaining_failures: usize,
        resolve_attempts: Arc<AtomicU64>,
        reconnect_calls: Arc<AtomicU64>,
        closed_mode: bool,
    }
    impl BlobRangeSource for FailNTimesSource {
        fn query_present(
            &mut self,
            blob_id: BlobId,
            offset: u64,
            len: u64,
        ) -> Result<Option<ResolvedRange>, PagerError> {
            self.inner.query_present(blob_id, offset, len)
        }
        fn resolve_range(
            &mut self,
            blob_id: BlobId,
            offset: u64,
            len: u64,
        ) -> Result<ResolvedRange, PagerError> {
            self.resolve_attempts.fetch_add(1, Ordering::Relaxed);
            if self.remaining_failures > 0 {
                self.remaining_failures -= 1;
                if self.closed_mode {
                    return Err(PagerError::Closed);
                }
                return Err(PagerError::Remote {
                    code: ErrorCode::Io,
                    message: "transient upstream store 503".into(),
                });
            }
            self.inner.resolve_range(blob_id, offset, len)
        }
        fn reconnect(&mut self) -> Result<(), PagerError> {
            self.reconnect_calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    // Case 1: Retryable fetch error fails N = 3 times then succeeds without reconnecting.
    let attempts = Arc::new(AtomicU64::new(0));
    let reconnects = Arc::new(AtomicU64::new(0));
    let source = FailNTimesSource {
        inner: InMemorySource::new("retry-n", Arc::clone(&store), unit as u64),
        remaining_failures: 3,
        resolve_attempts: Arc::clone(&attempts),
        reconnect_calls: Arc::clone(&reconnects),
        closed_mode: false,
    };
    let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let (plan, resolver) = RamRestoreResolver::prepare(
        tree.clone(),
        ram.len() as u64,
        source,
        Arc::clone(&region),
        8,
    )
    .unwrap();
    let resolver = resolver.with_retry_policy(RamRestoreRetryPolicy {
        max_elapsed: Duration::from_secs(2),
        retry_delay: Duration::from_millis(5),
        ..RamRestoreRetryPolicy::default()
    });

    resolver.on_missing(0, EXTENT_PAGE_SIZE).unwrap();
    assert_eq!(&region.image()[0..unit], &ram[0..unit]);
    assert_eq!(attempts.load(Ordering::Relaxed), 4);
    assert_eq!(reconnects.load(Ordering::Relaxed), 0);
    let c = resolver.counters();
    assert_eq!(c.retries, 3);
    assert_eq!(c.pager_requests, plan.pager_requests() + 4);
    assert_eq!(c.faults_resolved, 1);
    assert!(c.total_blocked >= Duration::from_millis(10));

    // Case 2: Transport error fails N = 2 times, reconnects each time, then succeeds.
    let attempts2 = Arc::new(AtomicU64::new(0));
    let reconnects2 = Arc::new(AtomicU64::new(0));
    let source2 = FailNTimesSource {
        inner: InMemorySource::new("retry-transport", Arc::clone(&store), unit as u64),
        remaining_failures: 2,
        resolve_attempts: Arc::clone(&attempts2),
        reconnect_calls: Arc::clone(&reconnects2),
        closed_mode: true,
    };
    let region2 = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let (_plan2, resolver2) =
        RamRestoreResolver::prepare(tree, ram.len() as u64, source2, Arc::clone(&region2), 8)
            .unwrap();
    let resolver2 = resolver2.with_retry_policy(RamRestoreRetryPolicy {
        max_elapsed: Duration::from_secs(2),
        retry_delay: Duration::from_millis(5),
        ..RamRestoreRetryPolicy::default()
    });
    resolver2.on_missing(0, EXTENT_PAGE_SIZE).unwrap();
    assert_eq!(&region2.image()[0..unit], &ram[0..unit]);
    assert_eq!(attempts2.load(Ordering::Relaxed), 3);
    assert_eq!(reconnects2.load(Ordering::Relaxed), 2);
    assert_eq!(resolver2.counters().retries, 2);
}

#[test]
fn non_retryable_errors_returned_at_once_without_retry() {
    let unit = 64 * 1024usize;
    let ram = pattern_bytes(unit, 102);
    let store = Arc::new(MemoryStore::new());
    let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

    struct FixedErrSource {
        err: Option<PagerError>,
        calls: Arc<AtomicU64>,
        reconnects: Arc<AtomicU64>,
    }
    impl BlobRangeSource for FixedErrSource {
        fn query_present(
            &mut self,
            _blob_id: BlobId,
            _offset: u64,
            _len: u64,
        ) -> Result<Option<ResolvedRange>, PagerError> {
            Ok(None)
        }
        fn resolve_range(
            &mut self,
            _blob_id: BlobId,
            _offset: u64,
            _len: u64,
        ) -> Result<ResolvedRange, PagerError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Err(self.err.take().expect("must not be called more than once"))
        }
        fn reconnect(&mut self) -> Result<(), PagerError> {
            self.reconnects.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    let cases: Vec<(&str, PagerError)> = vec![
        ("not_found", PagerError::NotFound("missing".into())),
        (
            "oob_local",
            PagerError::OutOfBounds {
                offset: 0,
                len: 4096,
                total: 0,
            },
        ),
        (
            "oob_remote",
            PagerError::Remote {
                code: ErrorCode::OutOfBounds,
                message: "past end".into(),
            },
        ),
        (
            "invalid_request",
            PagerError::InvalidRequest("bad tag".into()),
        ),
        (
            "invalid_config",
            PagerError::InvalidConfig("bad cfg".into()),
        ),
        (
            "quota_exceeded",
            PagerError::QuotaExceeded("budget exhausted".into()),
        ),
        ("unauthorized", PagerError::Unauthorized("revoked".into())),
        (
            "unsupported_version_local",
            PagerError::UnsupportedVersion {
                found: 1,
                min: 2,
                max: 2,
            },
        ),
        (
            "unsupported_version_remote",
            PagerError::Remote {
                code: ErrorCode::UnsupportedVersion,
                message: "v1".into(),
            },
        ),
        ("protocol", PagerError::Protocol("bad frame".into())),
        (
            "verification_failed",
            PagerError::VerificationFailed("digest mismatch".into()),
        ),
        (
            "external_changed",
            PagerError::ExternalContentChanged("etag changed".into()),
        ),
        (
            "http_400",
            PagerError::Blob(BlobError::HttpStatus {
                status: 400,
                message: "bad request".into(),
            }),
        ),
    ];

    for (label, err) in cases {
        let calls = Arc::new(AtomicU64::new(0));
        let reconnects = Arc::new(AtomicU64::new(0));
        let source = FixedErrSource {
            err: Some(err),
            calls: Arc::clone(&calls),
            reconnects: Arc::clone(&reconnects),
        };
        let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
        let (_plan, resolver) = RamRestoreResolver::prepare(
            tree.clone(),
            ram.len() as u64,
            source,
            Arc::clone(&region),
            8,
        )
        .unwrap();
        let resolver = resolver.with_retry_policy(RamRestoreRetryPolicy {
            max_elapsed: Duration::from_secs(5),
            retry_delay: Duration::from_millis(50),
            ..RamRestoreRetryPolicy::default()
        });
        let t0 = Instant::now();
        assert!(
            resolver.on_missing(0, EXTENT_PAGE_SIZE).is_err(),
            "case {label} should fail"
        );
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "case {label} must not be retried"
        );
        assert_eq!(
            reconnects.load(Ordering::Relaxed),
            0,
            "case {label} must not reconnect"
        );
        assert_eq!(
            resolver.counters().retries,
            0,
            "case {label} retries counter must be 0"
        );
        assert!(
            t0.elapsed() < Duration::from_millis(50),
            "case {label} must return immediately"
        );
        assert!(region.image().iter().all(|&b| b == 0));
    }
}

#[test]
fn unrecovered_error_names_blob_range_and_retries_then_later_fault_succeeds() {
    let unit = 64 * 1024usize;
    let mut ram = vec![0u8; 3 * unit];
    // [0..unit): zero (for fast-path concurrency check while another thread sleeps in retry)
    // [unit..3*unit): 2-unit data run
    ram[unit..3 * unit].copy_from_slice(&pattern_bytes(2 * unit, 103));
    let store = Arc::new(MemoryStore::new());
    let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();
    let ExtentSource::Blob { blob_id, .. } = tree.all_runs()[0].source else {
        panic!("expected Blob run");
    };

    struct ToggleFailSource {
        inner: InMemorySource,
        fail: Arc<std::sync::atomic::AtomicBool>,
        calls: Arc<AtomicU64>,
    }
    impl BlobRangeSource for ToggleFailSource {
        fn query_present(
            &mut self,
            blob_id: BlobId,
            offset: u64,
            len: u64,
        ) -> Result<Option<ResolvedRange>, PagerError> {
            self.inner.query_present(blob_id, offset, len)
        }
        fn resolve_range(
            &mut self,
            blob_id: BlobId,
            offset: u64,
            len: u64,
        ) -> Result<ResolvedRange, PagerError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.fail.load(Ordering::Acquire) {
                return Err(PagerError::Remote {
                    code: ErrorCode::Io,
                    message: "persistent upstream outage".into(),
                });
            }
            self.inner.resolve_range(blob_id, offset, len)
        }
    }

    let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let calls = Arc::new(AtomicU64::new(0));
    let source = ToggleFailSource {
        inner: InMemorySource::new("never-recovers", Arc::clone(&store), unit as u64),
        fail: Arc::clone(&fail),
        calls: Arc::clone(&calls),
    };
    let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let (_plan, resolver) =
        RamRestoreResolver::prepare(tree, ram.len() as u64, source, Arc::clone(&region), 8)
            .unwrap();
    let policy = RamRestoreRetryPolicy {
        max_elapsed: Duration::from_millis(80),
        retry_delay: Duration::from_millis(15),
        ..RamRestoreRetryPolicy::default()
    };
    let resolver = Arc::new(resolver.with_retry_policy(policy));
    assert_eq!(resolver.retry_policy(), policy);

    // Spawn a concurrent reader on the zero range while the main thread sleeps in retries:
    // proves `self.state` is not held across retry sleeps.
    let res_bg = Arc::clone(&resolver);
    let calls_bg = Arc::clone(&calls);
    let fast_path_thread = thread::spawn(move || {
        while calls_bg.load(Ordering::Relaxed) == 0 {
            thread::yield_now();
        }
        let t0 = Instant::now();
        res_bg.on_missing(0, EXTENT_PAGE_SIZE).unwrap();
        let _ = res_bg.first_touch_order();
        let _ = res_bg.counters();
        t0.elapsed()
    });

    let t0 = Instant::now();
    let err = resolver
        .on_missing((2 * unit) as u64, EXTENT_PAGE_SIZE)
        .unwrap_err();
    let elapsed = t0.elapsed();
    let fast_elapsed = fast_path_thread.join().expect("fast-path thread");
    assert!(
        fast_elapsed < Duration::from_millis(40),
        "fast-path on_missing/state access blocked during retry sleep ({fast_elapsed:?})"
    );
    assert!(
        elapsed >= Duration::from_millis(75),
        "expected retry bound ~80ms, returned after {elapsed:?}"
    );

    let retries = resolver.counters().retries;
    assert!(retries >= 2, "expected >= 2 retries, got {retries}");
    assert_eq!(calls.load(Ordering::Relaxed), retries + 1);
    assert_eq!(resolver.counters().faults_resolved, 0);
    assert!(region.image().iter().all(|&b| b == 0));

    let msg = err.to_string();
    let expected_blob = format_blob_id(&blob_id);
    let blob_range = format!("[{unit}..{})", unit as u64 + EXTENT_PAGE_SIZE);
    let img_range = format!("[{}..{})", 2 * unit, (2 * unit) as u64 + EXTENT_PAGE_SIZE);
    assert!(
        msg.contains(&expected_blob),
        "error must name blob {expected_blob}: {msg}"
    );
    assert!(
        msg.contains(&blob_range) && msg.contains(&img_range),
        "error must name blob range {blob_range} and image range {img_range}: {msg}"
    );
    assert!(
        msg.contains(&format!("{retries} retries")) && msg.contains("ms"),
        "error must name retry count ({retries}) and duration: {msg}"
    );

    // A later on_missing for the same range starts fresh and succeeds once recovered.
    fail.store(false, Ordering::Release);
    resolver
        .on_missing((2 * unit) as u64, EXTENT_PAGE_SIZE)
        .unwrap();
    assert_eq!(
        &region.image()[2 * unit..3 * unit],
        &ram[2 * unit..3 * unit]
    );
    assert_eq!(resolver.counters().faults_resolved, 1);
    assert_eq!(resolver.counters().retries, retries);

    // Also check transport reconnect exhaustion names blob, range, retries, and elapsed.
    struct AlwaysDownTransport {
        reconnect_attempts: Arc<AtomicU64>,
    }
    impl BlobRangeSource for AlwaysDownTransport {
        fn query_present(
            &mut self,
            _blob_id: BlobId,
            _offset: u64,
            _len: u64,
        ) -> Result<Option<ResolvedRange>, PagerError> {
            Ok(None)
        }
        fn resolve_range(
            &mut self,
            _blob_id: BlobId,
            _offset: u64,
            _len: u64,
        ) -> Result<ResolvedRange, PagerError> {
            Err(PagerError::Closed)
        }
        fn reconnect(&mut self) -> Result<(), PagerError> {
            self.reconnect_attempts.fetch_add(1, Ordering::Relaxed);
            Err(PagerError::Io(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "pager socket refused",
            )))
        }
    }

    let reconn_attempts = Arc::new(AtomicU64::new(0));
    let down_src = AlwaysDownTransport {
        reconnect_attempts: Arc::clone(&reconn_attempts),
    };
    let down_reg = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let (_plan2, down_res) = RamRestoreResolver::prepare(
        resolver.tree().clone(),
        ram.len() as u64,
        down_src,
        down_reg,
        8,
    )
    .unwrap();
    let down_res = down_res.with_retry_policy(RamRestoreRetryPolicy {
        max_elapsed: Duration::from_millis(60),
        retry_delay: Duration::from_millis(15),
        ..RamRestoreRetryPolicy::default()
    });
    let err2 = down_res
        .on_missing((2 * unit) as u64, EXTENT_PAGE_SIZE)
        .unwrap_err();
    let msg2 = err2.to_string();
    let down_retries = down_res.counters().retries;
    assert!(
        down_retries >= 2,
        "expected >= 2 reconnect retries, got {down_retries}"
    );
    assert_eq!(reconn_attempts.load(Ordering::Relaxed), down_retries + 1);
    assert!(msg2.contains(&expected_blob), "missing blob: {msg2}");
    assert!(
        msg2.contains(&blob_range) && msg2.contains(&img_range),
        "missing range: {msg2}"
    );
    assert!(
        msg2.contains(&format!("{down_retries} retries")) && msg2.contains("ms"),
        "missing retry details: {msg2}"
    );
}

#[test]
fn fetch_retry_backoff_doubles_to_cap_while_reconnect_stays_fixed() {
    assert_eq!(
        RamRestoreRetryPolicy::default().max_retry_delay,
        Duration::from_secs(1)
    );
    assert_eq!(DEFAULT_RESOLVE_MAX_RETRY_DELAY, Duration::from_secs(1));

    let unit = 64 * 1024usize;
    let ram = pattern_bytes(unit, 104);
    let store = Arc::new(MemoryStore::new());
    let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

    // Case 1: Retryable fetch failures double from 20ms -> 40ms -> 40ms (capped at 40ms).
    // Six failures sleep 20 + 40*5 = 220ms; uncapped doubling would sleep 1260ms.
    struct RecordingFetchSource {
        inner: InMemorySource,
        remaining_failures: usize,
        timestamps: Arc<Mutex<Vec<Instant>>>,
    }
    impl BlobRangeSource for RecordingFetchSource {
        fn query_present(
            &mut self,
            blob_id: BlobId,
            offset: u64,
            len: u64,
        ) -> Result<Option<ResolvedRange>, PagerError> {
            self.inner.query_present(blob_id, offset, len)
        }
        fn resolve_range(
            &mut self,
            blob_id: BlobId,
            offset: u64,
            len: u64,
        ) -> Result<ResolvedRange, PagerError> {
            self.timestamps.lock().unwrap().push(Instant::now());
            if self.remaining_failures > 0 {
                self.remaining_failures -= 1;
                return Err(PagerError::Remote {
                    code: ErrorCode::Io,
                    message: "transient store failure".into(),
                });
            }
            self.inner.resolve_range(blob_id, offset, len)
        }
    }

    let timestamps = Arc::new(Mutex::new(Vec::new()));
    let src = RecordingFetchSource {
        inner: InMemorySource::new("backoff-cap", Arc::clone(&store), unit as u64),
        remaining_failures: 6,
        timestamps: Arc::clone(&timestamps),
    };
    let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let (_plan, resolver) =
        RamRestoreResolver::prepare(tree.clone(), ram.len() as u64, src, Arc::clone(&region), 8)
            .unwrap();
    let resolver = resolver.with_retry_policy(RamRestoreRetryPolicy {
        max_elapsed: Duration::from_secs(5),
        retry_delay: Duration::from_millis(20),
        max_retry_delay: Duration::from_millis(40),
    });

    let t0 = Instant::now();
    resolver.on_missing(0, EXTENT_PAGE_SIZE).unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(region.image(), ram);
    assert_eq!(resolver.counters().retries, 6);

    let ts = timestamps.lock().unwrap();
    assert_eq!(ts.len(), 7);
    let gaps: Vec<Duration> = ts
        .windows(2)
        .map(|w| w[1].saturating_duration_since(w[0]))
        .collect();
    // Gap 0 >= ~20ms; gaps 1..=5 >= ~40ms (doubled and then held at cap).
    assert!(
        gaps[0] >= Duration::from_millis(15),
        "first gap should be >= ~20ms: {gaps:?}"
    );
    for (i, gap) in gaps.iter().enumerate().skip(1) {
        assert!(
            *gap >= Duration::from_millis(32),
            "gap[{i}] should reflect doubled/capped 40ms backoff: {gaps:?}"
        );
    }
    // Uncapped doubling (20+40+80+160+320+640 = 1260ms) would far exceed 800ms.
    assert!(
        elapsed < Duration::from_millis(800),
        "backoff should cap at 40ms (~220ms total), took {elapsed:?} ({gaps:?})"
    );

    // Case 2: Transport reconnect pacing stays fixed at retry_delay (10ms), unaffected by
    // max_retry_delay (1s). Six reconnect failures sleep ~60ms; doubling would take 630ms.
    struct RecordingReconnectSource {
        inner: InMemorySource,
        closed_once: bool,
        remaining_reconnect_failures: usize,
        reconnect_calls: Arc<AtomicU64>,
    }
    impl BlobRangeSource for RecordingReconnectSource {
        fn query_present(
            &mut self,
            blob_id: BlobId,
            offset: u64,
            len: u64,
        ) -> Result<Option<ResolvedRange>, PagerError> {
            self.inner.query_present(blob_id, offset, len)
        }
        fn resolve_range(
            &mut self,
            blob_id: BlobId,
            offset: u64,
            len: u64,
        ) -> Result<ResolvedRange, PagerError> {
            if !self.closed_once {
                self.closed_once = true;
                return Err(PagerError::Closed);
            }
            self.inner.resolve_range(blob_id, offset, len)
        }
        fn reconnect(&mut self) -> Result<(), PagerError> {
            self.reconnect_calls.fetch_add(1, Ordering::Relaxed);
            if self.remaining_reconnect_failures > 0 {
                self.remaining_reconnect_failures -= 1;
                return Err(PagerError::Io(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "daemon restarting",
                )));
            }
            Ok(())
        }
    }

    let reconn_calls = Arc::new(AtomicU64::new(0));
    let src2 = RecordingReconnectSource {
        inner: InMemorySource::new("reconn-fixed", Arc::clone(&store), unit as u64),
        closed_once: false,
        remaining_reconnect_failures: 6,
        reconnect_calls: Arc::clone(&reconn_calls),
    };
    let region2 = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let (_plan2, resolver2) =
        RamRestoreResolver::prepare(tree, ram.len() as u64, src2, Arc::clone(&region2), 8).unwrap();
    let resolver2 = resolver2.with_retry_policy(RamRestoreRetryPolicy {
        max_elapsed: Duration::from_secs(5),
        retry_delay: Duration::from_millis(10),
        max_retry_delay: Duration::from_secs(1),
    });

    let t1 = Instant::now();
    resolver2.on_missing(0, EXTENT_PAGE_SIZE).unwrap();
    let elapsed2 = t1.elapsed();
    assert_eq!(region2.image(), ram);
    assert_eq!(reconn_calls.load(Ordering::Relaxed), 7);
    // 6 failed reconnects + 1 resolve retry after successful reconnect = 7 retries.
    assert_eq!(resolver2.counters().retries, 7);
    assert!(
        elapsed2 >= Duration::from_millis(50) && elapsed2 < Duration::from_millis(450),
        "transport reconnects must stay at fixed 10ms pacing (~60ms), took {elapsed2:?}"
    );
}
