use std::fs::{self, File, TryLockError};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use rvisor_blob::{
    BlobId, BlobStore, DEFAULT_FETCH_UNIT, EXTENT_PAGE_SIZE, ExtentRun, ExtentSource, ExtentTree,
    ExtentTreeNode, MemoryStore,
};
use rvisor_protocol::{JobId, PlacementEpoch};

use crate::client::ResolvedRange;
use crate::error::PagerError;
use crate::ram_restore::helpers::{IntervalSet, PlanBuilder, file_identity, kept_or_later};
use crate::ram_restore::{
    ApplyStats, BlobRangeSource, FetchedImageRanges, RamPiece, RamRestorePlan, RamRestoreResolver,
    fetch_image_ranges,
};

use super::{
    InMemorySource, MemoryRamRegion, RecordingSource, RegionOp, ScriptedSource,
    build_sample_ram_image, pattern_bytes,
};

#[test]
fn interval_set_merge_bridge_and_newly_covered() {
    let mut set = IntervalSet::default();
    assert_eq!(set.missing_subranges(0, 100), vec![(0, 100)]);
    assert_eq!(set.insert_range(10, 20), 10);
    assert_eq!(set.insert_range(30, 40), 10);
    assert_eq!(
        set.missing_subranges(0, 50),
        vec![(0, 10), (20, 30), (40, 50)]
    );
    // Bridge touching both
    assert_eq!(set.insert_range(20, 30), 10);
    assert!(set.contains_range(10, 40));
    assert_eq!(set.intervals.len(), 1);
    // Partial overlap on both sides
    assert_eq!(set.insert_range(5, 45), 10);
    assert_eq!(set.insert_range(15, 25), 0);
    assert_eq!(set.missing_subranges(0, 50), vec![(0, 5), (45, 50)]);
}

#[test]
fn full_resident_plan_has_no_missing_and_skips_zero_runs() {
    let unit = DEFAULT_FETCH_UNIT;
    let ram = build_sample_ram_image(unit);
    let store = Arc::new(MemoryStore::new());
    let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

    let mut source = InMemorySource::new("full-res", Arc::clone(&store), unit as u64);
    source.warm_all(&tree);

    let mut plan = RamRestorePlan::build(&tree, ram.len() as u64, &mut source).unwrap();
    assert_eq!(plan.missing_bytes(), 0);
    assert!(plan.missing_ranges().is_empty());
    assert_eq!(plan.resident_bytes(), (32 * 1024 + 3 * unit) as u64);
    assert_eq!(plan.zero_bytes(), ram.len() as u64 - plan.resident_bytes());
    // Only the 2 non-zero data runs triggered query_present; zero runs caused 0 requests.
    assert_eq!(source.query_calls.load(Ordering::Relaxed), 2);
    assert_eq!(source.resolve_calls.load(Ordering::Relaxed), 0);
    assert_eq!(source.total_unit_fetches(), 0);

    let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let stats = plan.apply_resident(&region).unwrap();
    assert_eq!(stats.bytes_mapped, plan.resident_bytes());
    assert_eq!(stats.bytes_filled, 0);
    assert_eq!(region.image(), ram);

    // Zero runs and resident ranges resolved via on_missing make 0 pager requests.
    let resolver =
        RamRestoreResolver::from_plan(tree, &plan, source, Arc::clone(&region), 64).unwrap();
    resolver.on_missing(0, unit as u64).unwrap();
    resolver
        .on_missing((2 * unit) as u64, EXTENT_PAGE_SIZE)
        .unwrap();
    let c = resolver.counters();
    assert_eq!(c.faults_resolved, 0);
    assert_eq!(c.bytes_fetched_by_faults, 0);
    assert_eq!(c.pager_requests, 2);
    assert!(resolver.first_touch_order().is_empty());
}

#[test]
fn sixteen_kib_host_page_routes_unaligned_to_fill_and_aligned_to_map() {
    let page16k = 16 * 1024u64;
    let unit = 64 * 1024usize;
    let mut ram = vec![0u8; 3 * unit];
    // Aligned 32 KiB run at 0..32 KiB (image_offset=0, file_offset=0, len=32 KiB -> map_piece).
    ram[0..32 * 1024].copy_from_slice(&pattern_bytes(32 * 1024, 3));
    // Unaligned 4 KiB run at 64 KiB + 4 KiB (image_offset not 16 KiB-aligned, len=4 KiB -> fill).
    ram[unit + 4096..unit + 8192].copy_from_slice(&pattern_bytes(4096, 4));
    // Aligned offset 2*unit, unaligned len 20 KiB -> fill (faulted on demand).
    ram[2 * unit..2 * unit + 20 * 1024].copy_from_slice(&pattern_bytes(20 * 1024, 5));

    let store = Arc::new(MemoryStore::new());
    let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

    // Warm the first two runs, leave the third missing.
    let mut source = InMemorySource::new("16k", Arc::clone(&store), unit as u64);
    for run in tree.all_runs() {
        if run.guest_offset < (2 * unit) as u64
            && let ExtentSource::Blob { blob_id, .. } = run.source
        {
            source.warm_unit(blob_id, 0);
        }
    }

    let region = Arc::new(MemoryRamRegion::new(ram.len(), page16k));
    let (plan, resolver) =
        RamRestoreResolver::prepare(tree, ram.len() as u64, source, Arc::clone(&region), 16)
            .unwrap();
    assert_eq!(plan.resident_bytes(), (32 * 1024 + 4096) as u64);
    assert_eq!(plan.missing_bytes(), (20 * 1024) as u64);

    // Trigger demand fault for the third run (20 KiB -> must go through fill).
    resolver.on_missing((2 * unit) as u64, 4096).unwrap();

    assert_eq!(region.image(), ram);
    let ops = region.ops();
    assert!(ops.contains(&RegionOp::MapPiece {
        image_offset: 0,
        file_offset: 0,
        len: 32 * 1024,
    }));
    assert!(ops.contains(&RegionOp::Fill {
        image_offset: (unit + 4096) as u64,
        len: 4096,
    }));
    assert!(ops.contains(&RegionOp::Fill {
        image_offset: (2 * unit) as u64,
        len: 20 * 1024,
    }));

    let c = resolver.counters();
    assert_eq!(c.bytes_mapped, 32 * 1024);
    assert_eq!(c.bytes_filled, 4096 + 20 * 1024);
}

#[test]
fn refuses_peer_run_size_mismatch_and_out_of_bounds_fault() {
    let store = Arc::new(MemoryStore::new());
    let ram = pattern_bytes(16 * 1024, 7);
    let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 64 * 1024, &[]).unwrap();

    let mut source = InMemorySource::new("errors", Arc::clone(&store), 64 * 1024);

    // Wrong ram_bytes is refused.
    let err = RamRestorePlan::build(&tree, ram.len() as u64 + 4096, &mut source).unwrap_err();
    assert!(matches!(err, PagerError::InvalidRequest(_)));

    // Out-of-bounds fault is an error, never a panic.
    let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let (_plan, resolver) =
        RamRestoreResolver::prepare(tree, ram.len() as u64, source, region, 8).unwrap();
    assert!(matches!(
        resolver.on_missing(ram.len() as u64, 4096),
        Err(PagerError::OutOfBounds { .. })
    ));
    assert!(matches!(
        resolver.on_missing(ram.len() as u64 - 4096, 8192),
        Err(PagerError::OutOfBounds { .. })
    ));
    assert!(matches!(
        resolver.on_missing(u64::MAX, 4096),
        Err(PagerError::OutOfBounds { .. })
    ));

    // Tree containing an ExtentSource::Peer run is refused with a clear error.
    let peer_leaf = ExtentTreeNode::Leaf {
        bucket_index: 0,
        runs: vec![ExtentRun {
            guest_offset: 0,
            len: 4096,
            source: ExtentSource::Peer {
                worker_id: 3,
                job_id: JobId::new(1, 5),
                placement_epoch: PlacementEpoch(2),
                src_offset: 0,
            },
        }],
    };
    let (peer_root, _) = store.put_index(&peer_leaf.to_envelope().unwrap()).unwrap();
    let peer_tree = ExtentTree::load(store.as_ref(), peer_root, 4096).unwrap();
    let mut source2 = InMemorySource::new("peer-err", Arc::clone(&store), 64 * 1024);
    let err = RamRestorePlan::build(&peer_tree, 4096, &mut source2).unwrap_err();
    assert!(
        matches!(err, PagerError::InvalidRequest(ref msg) if msg.contains("Peer")),
        "expected clear Peer error, got {err:?}"
    );
    let err = fetch_image_ranges(&peer_tree, &[(0, 4096)], &mut source2).unwrap_err();
    assert!(
        matches!(err, PagerError::InvalidRequest(ref msg) if msg.contains("Peer")),
        "expected clear Peer error, got {err:?}"
    );
}

#[test]
fn apply_resident_second_call_and_after_prepare_does_not_overwrite() {
    let unit = 64 * 1024usize;
    let ram = pattern_bytes(2 * unit, 23);
    let store = Arc::new(MemoryStore::new());
    let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();
    let ExtentSource::Blob { blob_id, .. } = tree.all_runs()[0].source else {
        panic!("expected Blob run");
    };

    // 1. Explicit build -> apply_resident -> guest write + fault -> second apply_resident.
    let mut source = InMemorySource::new("reapply-1", Arc::clone(&store), unit as u64);
    source.warm_unit(blob_id, 0);
    let mut plan = RamRestorePlan::build(&tree, ram.len() as u64, &mut source).unwrap();
    let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let first = plan.apply_resident(&region).unwrap();
    assert_eq!(first.bytes_mapped, unit as u64);
    assert_eq!(first.bytes_filled, 0);

    let resolver =
        RamRestoreResolver::from_plan(tree.clone(), &plan, source, Arc::clone(&region), 8).unwrap();
    let dirty = vec![0xCCu8; 4096];
    region.write_guest_bytes(0, &dirty);
    resolver.on_missing(unit as u64, 4096).unwrap();

    let ops_before = region.ops().len();
    let second = plan.apply_resident(&region).unwrap();
    assert_eq!(second, ApplyStats::default());
    assert_eq!(region.ops().len(), ops_before);
    assert_eq!(&region.image()[0..4096], &dirty[..]);
    assert_eq!(plan.counters().bytes_mapped, unit as u64);
    assert_eq!(plan.counters().bytes_filled, 0);

    // 2. prepare -> guest write + fault -> apply_resident on returned plan.
    let mut source2 = InMemorySource::new("reapply-2", Arc::clone(&store), unit as u64);
    source2.warm_unit(blob_id, 0);
    let region2 = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let (mut plan2, resolver2) =
        RamRestoreResolver::prepare(tree, ram.len() as u64, source2, Arc::clone(&region2), 8)
            .unwrap();
    region2.write_guest_bytes(4096, &dirty);
    resolver2.on_missing(unit as u64, 4096).unwrap();

    let ops_before2 = region2.ops().len();
    let again = plan2.apply_resident(&region2).unwrap();
    assert_eq!(again, ApplyStats::default());
    assert_eq!(region2.ops().len(), ops_before2);
    assert_eq!(&region2.image()[4096..8192], &dirty[..]);
    assert_eq!(plan2.counters().bytes_mapped, unit as u64);
}

#[test]
fn shared_blob_nonzero_blob_offsets_and_unit_clipping_in_build_and_on_missing() {
    let unit = 64 * 1024usize;
    let ram_len = 8 * unit; // 512 KiB
    let mut ram = vec![0u8; ram_len];

    // Seven non-zero runs separated by zero gaps, packed into ONE shared 192 KiB blob (3 units):
    //   Run A: guest [0..16K)     -> blob [0..16K)     (unit 0 head)
    //   Run B: guest [64K..84K)   -> blob [16K..36K)   (strictly interior to unit 0)
    //   Run C: guest [192K..256K) -> blob [36K..100K)  (straddles unit 0 and unit 1)
    //   Run D: guest [320K..348K) -> blob [100K..128K) (unit 1 tail)
    //   Run E: guest [384K..404K) -> blob [128K..148K) (unit 2 head)
    //   Run F: guest [448K..476K) -> blob [148K..176K) (strictly interior to unit 2)
    //   Run G: guest [480K..496K) -> blob [176K..192K) (unit 2 tail)
    let layouts: [(usize, usize, u8); 7] = [
        (0, 16 * 1024, 31),
        (64 * 1024, 20 * 1024, 32),
        (192 * 1024, 64 * 1024, 33),
        (320 * 1024, 28 * 1024, 34),
        (384 * 1024, 20 * 1024, 35),
        (448 * 1024, 28 * 1024, 36),
        (480 * 1024, 16 * 1024, 37),
    ];
    for &(off, len, seed) in &layouts {
        ram[off..off + len].copy_from_slice(&pattern_bytes(len, seed));
    }
    let hot_ranges: Vec<(u64, u64)> = layouts
        .iter()
        .map(|&(off, len, _)| (off as u64, len as u64))
        .collect();

    let store = Arc::new(MemoryStore::new());
    let (tree, _) =
        ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &hot_ranges).unwrap();

    // Confirm all 7 runs were packed into one shared blob with the expected non-zero offsets.
    let runs = tree.all_runs();
    assert_eq!(runs.len(), 7);
    let shared_blob = match runs[0].source {
        ExtentSource::Blob { blob_id, .. } => blob_id,
        other => panic!("expected Blob run, got {other:?}"),
    };
    let expected_blob_offsets = [
        0u32,
        16 * 1024,
        36 * 1024,
        100 * 1024,
        128 * 1024,
        148 * 1024,
        176 * 1024,
    ];
    for (run, &exp_boff) in runs.iter().zip(&expected_blob_offsets) {
        assert_eq!(
            run.source,
            ExtentSource::Blob {
                blob_id: shared_blob,
                blob_offset: exp_boff,
            }
        );
    }

    // --- Subcase 1: Warm ONLY unit 0 ([0..64K)) at plan time ---
    let mut source1 = InMemorySource::new("shared-u0", Arc::clone(&store), unit as u64);
    source1.warm_unit(shared_blob, 0);
    let mut plan1 = RamRestorePlan::build(&tree, ram_len as u64, &mut source1).unwrap();

    // Resident pieces must be clipped strictly to Run A, Run B, and Run C's [0..28K) prefix.
    let resident_summary: Vec<(u64, u64, u64)> = plan1
        .pieces()
        .iter()
        .filter_map(|p| match *p {
            RamPiece::Resident {
                image_offset,
                file_offset,
                len,
                ..
            } => Some((image_offset, file_offset, len)),
            _ => None,
        })
        .collect();
    assert_eq!(
        resident_summary,
        vec![
            (0, 0, 16 * 1024),
            (64 * 1024, 16 * 1024, 20 * 1024),
            (192 * 1024, 36 * 1024, 28 * 1024),
        ]
    );
    assert_eq!(
        plan1.missing_ranges(),
        vec![
            (220 * 1024, 36 * 1024),
            (320 * 1024, 28 * 1024),
            (384 * 1024, 20 * 1024),
            (448 * 1024, 28 * 1024),
            (480 * 1024, 16 * 1024),
        ]
    );

    let region1 = Arc::new(MemoryRamRegion::new(ram_len, EXTENT_PAGE_SIZE));
    plan1.apply_resident(&region1).unwrap();
    let img1 = region1.image();
    assert_eq!(&img1[0..16 * 1024], &ram[0..16 * 1024]);
    assert!(img1[16 * 1024..64 * 1024].iter().all(|&b| b == 0));
    assert_eq!(&img1[64 * 1024..84 * 1024], &ram[64 * 1024..84 * 1024]);
    assert!(img1[84 * 1024..192 * 1024].iter().all(|&b| b == 0));
    assert_eq!(&img1[192 * 1024..220 * 1024], &ram[192 * 1024..220 * 1024]);
    assert!(img1[220 * 1024..ram_len].iter().all(|&b| b == 0));

    let resolver1 =
        RamRestoreResolver::from_plan(tree.clone(), &plan1, source1, Arc::clone(&region1), 16)
            .unwrap();

    // Fault one 4 KiB page inside Run F (blob [148K..176K), interior to unit 2 [128K..192K)):
    // unit 2 extends before Run F (into Run E) and after Run F (into Run G), so on_missing
    // must place ONLY Run F at [448K..476K) and leave Run E and Run G untouched (zeros).
    resolver1
        .on_missing(448 * 1024 + 8192, EXTENT_PAGE_SIZE)
        .unwrap();
    let img1 = region1.image();
    assert_eq!(&img1[448 * 1024..476 * 1024], &ram[448 * 1024..476 * 1024]);
    assert!(img1[384 * 1024..448 * 1024].iter().all(|&b| b == 0));
    assert!(img1[476 * 1024..ram_len].iter().all(|&b| b == 0));

    // Fault inside Run C's cold tail ([220K..256K), blob [64K..100K) inside unit 1 [64K..128K)):
    // clipped_blob_start (64K) > run_blob_start (36K) and unit 1 extends into Run D.
    resolver1
        .on_missing(220 * 1024 + 4096, EXTENT_PAGE_SIZE)
        .unwrap();
    let img1 = region1.image();
    assert_eq!(&img1[192 * 1024..256 * 1024], &ram[192 * 1024..256 * 1024]);
    assert!(img1[320 * 1024..348 * 1024].iter().all(|&b| b == 0));

    // Fault the remaining runs (D, E, G) and verify the entire image matches byte-for-byte.
    resolver1
        .resolve_in_order(&[
            (320 * 1024, EXTENT_PAGE_SIZE),
            (384 * 1024, EXTENT_PAGE_SIZE),
            (480 * 1024, EXTENT_PAGE_SIZE),
        ])
        .unwrap();
    assert_eq!(region1.image(), ram);

    // --- Subcase 2: Warm ONLY unit 1 ([64K..128K)) at plan time ---
    // On Run C (blob [36K..100K)), query_present returns [64K..128K): hit_start (64K) >
    // cur_blob (36K) and hit_start - run_blob_start == 28K, exercising the missing-prefix
    // + offset-shifted resident-suffix path in RamRestorePlan::build.
    let mut source2 = InMemorySource::new("shared-u1", Arc::clone(&store), unit as u64);
    source2.warm_unit(shared_blob, 1);
    let region2 = Arc::new(MemoryRamRegion::new(ram_len, EXTENT_PAGE_SIZE));
    let (plan2, resolver2) =
        RamRestoreResolver::prepare(tree, ram_len as u64, source2, Arc::clone(&region2), 16)
            .unwrap();

    let resident2: Vec<(u64, u64, u64)> = plan2
        .pieces()
        .iter()
        .filter_map(|p| match *p {
            RamPiece::Resident {
                image_offset,
                file_offset,
                len,
                ..
            } => Some((image_offset, file_offset, len)),
            _ => None,
        })
        .collect();
    assert_eq!(
        resident2,
        vec![
            (220 * 1024, 64 * 1024, 36 * 1024),
            (320 * 1024, 100 * 1024, 28 * 1024),
        ]
    );
    let img2 = region2.image();
    assert_eq!(&img2[220 * 1024..256 * 1024], &ram[220 * 1024..256 * 1024]);
    assert_eq!(&img2[320 * 1024..348 * 1024], &ram[320 * 1024..348 * 1024]);
    assert!(img2[0..220 * 1024].iter().all(|&b| b == 0));

    // Fault all remaining missing pieces and confirm full equality.
    for (off, len) in plan2.missing_ranges() {
        resolver2.on_missing(off, len).unwrap();
    }
    assert_eq!(region2.image(), ram);
}

#[test]
fn deduplicated_runs_same_blob_and_offset_not_coalesced_and_resolve_independently() {
    let unit = 64 * 1024usize;
    let store = Arc::new(MemoryStore::new());
    // Single 64 KiB blob with distinct slices in [0..16K), [16K..48K), [48K..64K).
    let mut blob_bytes = vec![0u8; unit];
    blob_bytes[0..16 * 1024].copy_from_slice(&pattern_bytes(16 * 1024, 41));
    let shared_slice = pattern_bytes(32 * 1024, 42);
    blob_bytes[16 * 1024..48 * 1024].copy_from_slice(&shared_slice);
    blob_bytes[48 * 1024..64 * 1024].copy_from_slice(&pattern_bytes(16 * 1024, 43));
    let (blob_id, _) = store.put_data(&blob_bytes).unwrap();

    // Two adjacent guest runs [0..32K) and [32K..64K) plus a third at [96K..128K), all
    // pointing to the exact same (blob_id, blob_offset = 16 KiB).
    let ram_len = 128 * 1024usize;
    let leaf = ExtentTreeNode::Leaf {
        bucket_index: 0,
        runs: vec![
            ExtentRun {
                guest_offset: 0,
                len: 32 * 1024,
                source: ExtentSource::Blob {
                    blob_id,
                    blob_offset: 16 * 1024,
                },
            },
            ExtentRun {
                guest_offset: 32 * 1024,
                len: 32 * 1024,
                source: ExtentSource::Blob {
                    blob_id,
                    blob_offset: 16 * 1024,
                },
            },
            ExtentRun {
                guest_offset: 96 * 1024,
                len: 32 * 1024,
                source: ExtentSource::Blob {
                    blob_id,
                    blob_offset: 16 * 1024,
                },
            },
        ],
    };
    let (root, _) = store.put_index(&leaf.to_envelope().unwrap()).unwrap();
    let tree = ExtentTree::load(store.as_ref(), root, ram_len as u64).unwrap();

    let mut expected = vec![0u8; ram_len];
    expected[0..32 * 1024].copy_from_slice(&shared_slice);
    expected[32 * 1024..64 * 1024].copy_from_slice(&shared_slice);
    expected[96 * 1024..128 * 1024].copy_from_slice(&shared_slice);

    // Warm path: PlanBuilder::push_resident MUST NOT coalesce the two adjacent runs!
    let mut warm_source = InMemorySource::new("dedup-warm", Arc::clone(&store), unit as u64);
    warm_source.warm_unit(blob_id, 0);
    let mut warm_plan = RamRestorePlan::build(&tree, ram_len as u64, &mut warm_source).unwrap();
    let res_pieces: Vec<(u64, u64, u64)> = warm_plan
        .pieces()
        .iter()
        .filter_map(|p| match *p {
            RamPiece::Resident {
                image_offset,
                file_offset,
                len,
                ..
            } => Some((image_offset, file_offset, len)),
            _ => None,
        })
        .collect();
    assert_eq!(
        res_pieces,
        vec![
            (0, 16 * 1024, 32 * 1024),
            (32 * 1024, 16 * 1024, 32 * 1024),
            (96 * 1024, 16 * 1024, 32 * 1024),
        ]
    );
    assert_eq!(warm_plan.resident_pieces(), 3);
    let warm_region = Arc::new(MemoryRamRegion::new(ram_len, EXTENT_PAGE_SIZE));
    warm_plan.apply_resident(&warm_region).unwrap();
    assert_eq!(warm_region.image(), expected);

    // Cold path: faulting run 1 places only [0..32K), leaving runs 2 and 3 untouched until
    // faulted individually.
    let cold_source = InMemorySource::new("dedup-cold", Arc::clone(&store), unit as u64);
    let cold_region = Arc::new(MemoryRamRegion::new(ram_len, EXTENT_PAGE_SIZE));
    let (_plan, resolver) = RamRestoreResolver::prepare(
        tree,
        ram_len as u64,
        cold_source,
        Arc::clone(&cold_region),
        8,
    )
    .unwrap();

    resolver.on_missing(4096, EXTENT_PAGE_SIZE).unwrap();
    let img = cold_region.image();
    assert_eq!(&img[0..32 * 1024], &shared_slice[..]);
    assert!(img[32 * 1024..ram_len].iter().all(|&b| b == 0));

    resolver
        .on_missing(32 * 1024 + 4096, EXTENT_PAGE_SIZE)
        .unwrap();
    let img = cold_region.image();
    assert_eq!(&img[32 * 1024..64 * 1024], &shared_slice[..]);
    assert!(img[64 * 1024..ram_len].iter().all(|&b| b == 0));

    resolver
        .on_missing(96 * 1024 + 8192, EXTENT_PAGE_SIZE)
        .unwrap();
    assert_eq!(cold_region.image(), expected);
}

/// Answers each query with the next scripted file, with or without the shared lock.

#[test]
fn pieces_of_one_cache_file_share_a_locked_descriptor_and_a_replacement_gets_its_own() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let page = EXTENT_PAGE_SIZE as usize;
    let cache_file = |name: &str, seed| {
        let path = dir.path().join(name);
        fs::write(&path, pattern_bytes(page, seed)).unwrap();
        path
    };
    let first = cache_file("first", 1);
    let other = cache_file("other", 2);
    let replacement = cache_file("replacement", 3);

    let store = MemoryStore::new();
    let (blob, _) = store.put_data(&pattern_bytes(page, 1)).unwrap();
    let (other_blob, _) = store.put_data(&pattern_bytes(page, 2)).unwrap();
    let runs = [blob, other_blob, blob, blob]
        .into_iter()
        .enumerate()
        .map(|(i, blob_id)| ExtentRun {
            guest_offset: (i * page) as u64,
            len: page as u64,
            source: ExtentSource::Blob {
                blob_id,
                blob_offset: 0,
            },
        })
        .collect();
    let leaf = ExtentTreeNode::Leaf {
        bucket_index: 0,
        runs,
    };
    let (root, _) = store.put_index(&leaf.to_envelope().unwrap()).unwrap();
    let ram_len = 4 * page;
    let tree = ExtentTree::load(&store, root, ram_len as u64).unwrap();

    // `blob` is answered from `first` without the lock, from `first` again with it, and then
    // from the file that replaced it.
    let mut source = ScriptedSource(
        vec![
            (first.clone(), false),
            (other, true),
            (first.clone(), true),
            (replacement, true),
        ]
        .into_iter(),
    );
    let mut plan = RamRestorePlan::build(&tree, ram_len as u64, &mut source).unwrap();
    let files: Vec<&Arc<File>> = plan
        .pieces()
        .iter()
        .map(|piece| match piece {
            RamPiece::Resident { file, .. } => file,
            _ => panic!("expected a resident piece"),
        })
        .collect();
    assert_eq!(files.len(), 4);
    assert!(Arc::ptr_eq(files[0], files[2]));
    assert!(!Arc::ptr_eq(files[0], files[1]));
    assert!(!Arc::ptr_eq(files[0], files[3]));
    assert!(matches!(
        File::open(&first).unwrap().try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));

    let region = Arc::new(MemoryRamRegion::new(ram_len, EXTENT_PAGE_SIZE));
    plan.apply_resident(&region).unwrap();
    let expected = [1, 2, 1, 3].map(|seed| pattern_bytes(page, seed)).concat();
    assert_eq!(region.image(), expected);
}

#[test]
fn a_later_answer_stays_open_when_the_kept_descriptor_cannot_be_locked() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let path = dir.path().join("cache-file");
    fs::write(&path, b"x").unwrap();
    let kept = Arc::new(File::open(&path).unwrap());
    let later = || File::open(&path).unwrap();
    let failed = TryLockError::Error(io::Error::from(io::ErrorKind::OutOfMemory));

    assert!(Arc::ptr_eq(&kept_or_later(&kept, later(), Ok(())), &kept));
    let blocked = kept_or_later(&kept, later(), Err(TryLockError::WouldBlock));
    assert!(Arc::ptr_eq(&blocked, &kept));
    assert!(!Arc::ptr_eq(
        &kept_or_later(&kept, later(), Err(failed)),
        &kept
    ));
}

#[test]
fn contiguous_pieces_coalesce_only_on_one_descriptor() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let path = dir.path().join("cache-file");
    let page = EXTENT_PAGE_SIZE;
    fs::write(&path, pattern_bytes(3 * page as usize, 5)).unwrap();
    let (blob, _) = MemoryStore::new().put_data(b"x").unwrap();
    let unlocked = Arc::new(File::open(&path).unwrap());
    let key = file_identity(&unlocked).map(|id| (blob, id));
    let locked = Arc::new(File::open(&path).unwrap());
    locked.try_lock_shared().unwrap();

    let mut builder = PlanBuilder::default();
    builder.push_resident(0, Arc::clone(&unlocked), 0, page, key);
    builder.push_resident(page, Arc::clone(&unlocked), page, page, key);
    assert_eq!(builder.pieces.len(), 1);
    // The same file through the descriptor that holds the lock: its piece must keep it.
    builder.push_resident(2 * page, locked, 2 * page, page, key);
    assert_eq!(builder.pieces.len(), 2);
    assert!(matches!(
        File::open(&path).unwrap().try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
}

#[test]
fn rejects_non_covering_and_zero_length_spans_in_build_and_on_missing() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let blob_path = dir.path().join("blob.bin");
    let blob_data = pattern_bytes(64 * 1024, 71);
    fs::write(&blob_path, &blob_data).unwrap();

    let store = Arc::new(MemoryStore::new());
    let (blob_id, _) = store.put_data(&blob_data).unwrap();
    // Single 16 KiB run at blob_offset = 16 KiB (blob range [16K..32K)).
    let leaf = ExtentTreeNode::Leaf {
        bucket_index: 0,
        runs: vec![ExtentRun {
            guest_offset: 0,
            len: 16 * 1024,
            source: ExtentSource::Blob {
                blob_id,
                blob_offset: 16 * 1024,
            },
        }],
    };
    let (root, _) = store.put_index(&leaf.to_envelope().unwrap()).unwrap();
    let tree = ExtentTree::load(store.as_ref(), root, 16 * 1024).unwrap();

    struct FixedSpanSource {
        path: PathBuf,
        total_len: u64,
        query_span: Option<(u64, u64)>,
        resolve_span: (u64, u64),
    }
    impl BlobRangeSource for FixedSpanSource {
        fn query_present(
            &mut self,
            _blob_id: BlobId,
            _offset: u64,
            _len: u64,
        ) -> Result<Option<ResolvedRange>, PagerError> {
            match self.query_span {
                None => Ok(None),
                Some((present_offset, present_len)) => Ok(Some(ResolvedRange {
                    file: File::open(&self.path)?,
                    present_offset,
                    present_len,
                    total_len: self.total_len,
                })),
            }
        }
        fn resolve_range(
            &mut self,
            _blob_id: BlobId,
            _offset: u64,
            _len: u64,
        ) -> Result<ResolvedRange, PagerError> {
            let (present_offset, present_len) = self.resolve_span;
            Ok(ResolvedRange {
                file: File::open(&self.path)?,
                present_offset,
                present_len,
                total_len: self.total_len,
            })
        }
    }

    // build() rejects zero-length, non-overlapping (before/after), and overflowing spans.
    for bad_query in [
        (16 * 1024, 0),     // zero-length
        (0, 16 * 1024),     // strictly before [16K..32K)
        (32 * 1024, 4096),  // strictly after [16K..32K)
        (u64::MAX - 8, 16), // overflowing end
    ] {
        let mut src = FixedSpanSource {
            path: blob_path.clone(),
            total_len: blob_data.len() as u64,
            query_span: Some(bad_query),
            resolve_span: (0, 0),
        };
        let err = RamRestorePlan::build(&tree, 16 * 1024, &mut src).unwrap_err();
        assert!(
            matches!(err, PagerError::Protocol(_)),
            "build should reject query span {bad_query:?}, got {err:?}"
        );
    }

    // on_missing() rejects zero-length, non-covering (starts after / ends before), and
    // overflowing spans for a fault on [4K..12K) (blob range [20K..28K)).
    for bad_resolve in [
        (20 * 1024, 0),         // zero-length
        (24 * 1024, 8192),      // starts after req_blob_start (20K)
        (16 * 1024, 8192),      // ends at 24K < req_blob_end (28K)
        (0, 16 * 1024),         // completely disjoint before
        (32 * 1024, 16 * 1024), // completely disjoint after
        (u64::MAX - 8, 16),     // overflowing end
    ] {
        let src = FixedSpanSource {
            path: blob_path.clone(),
            total_len: blob_data.len() as u64,
            query_span: None,
            resolve_span: bad_resolve,
        };
        let region = Arc::new(MemoryRamRegion::new(16 * 1024, EXTENT_PAGE_SIZE));
        let (_plan, resolver) =
            RamRestoreResolver::prepare(tree.clone(), 16 * 1024, src, region, 8).unwrap();
        let err = resolver.on_missing(4096, 8192).unwrap_err();
        assert!(
            matches!(err, PagerError::Protocol(_)),
            "on_missing should reject resolve span {bad_resolve:?}, got {err:?}"
        );
    }
}

#[test]
fn from_plan_refuses_mismatched_tree_root_and_unapplied_resident_plan() {
    let unit = 64 * 1024usize;
    let store = Arc::new(MemoryStore::new());
    let ram_a = pattern_bytes(unit, 81);
    let ram_b = pattern_bytes(unit, 82);
    let (tree_a, _) = ExtentTree::write_full(store.as_ref(), &ram_a, 4 * 1024 * 1024, &[]).unwrap();
    let (tree_b, _) = ExtentTree::write_full(store.as_ref(), &ram_b, 4 * 1024 * 1024, &[]).unwrap();
    assert_ne!(tree_a.root_blob(), tree_b.root_blob());
    assert_eq!(tree_a.total_size(), tree_b.total_size());

    // 1. Plan built for tree_a (with resident bytes applied) is refused for tree_b even
    //    though total_size matches.
    let mut src1 = InMemorySource::new("root-mismatch", Arc::clone(&store), unit as u64);
    src1.warm_all(&tree_a);
    let mut plan_a = RamRestorePlan::build(&tree_a, unit as u64, &mut src1).unwrap();
    let region1 = Arc::new(MemoryRamRegion::new(unit, EXTENT_PAGE_SIZE));
    plan_a.apply_resident(&region1).unwrap();
    let err = RamRestoreResolver::from_plan(tree_b, &plan_a, src1, region1, 8)
        .err()
        .expect("expected mismatched root error");
    assert!(matches!(err, PagerError::InvalidRequest(_)));

    // 2. Plan with resident_bytes > 0 whose apply_resident was never called is refused.
    let mut src2 = InMemorySource::new("unapplied", Arc::clone(&store), unit as u64);
    src2.warm_all(&tree_a);
    let plan_unapplied = RamRestorePlan::build(&tree_a, unit as u64, &mut src2).unwrap();
    assert!(plan_unapplied.resident_bytes() > 0);
    let region2 = Arc::new(MemoryRamRegion::new(unit, EXTENT_PAGE_SIZE));
    let err = RamRestoreResolver::from_plan(tree_a.clone(), &plan_unapplied, src2, region2, 8)
        .err()
        .expect("expected unapplied resident plan error");
    assert!(matches!(err, PagerError::InvalidRequest(_)));

    // 3. Plan with resident_bytes == 0 succeeds in from_plan without calling apply_resident.
    let mut src3 = InMemorySource::new("zero-res", Arc::clone(&store), unit as u64);
    let plan_cold = RamRestorePlan::build(&tree_a, unit as u64, &mut src3).unwrap();
    assert_eq!(plan_cold.resident_bytes(), 0);
    let region3 = Arc::new(MemoryRamRegion::new(unit, EXTENT_PAGE_SIZE));
    assert!(RamRestoreResolver::from_plan(tree_a, &plan_cold, src3, region3, 8).is_ok());
}

#[test]
fn ram_piece_end_saturates_and_span_past_total_len_is_rejected() {
    assert_eq!(
        RamPiece::Zero {
            image_offset: u64::MAX - 10,
            len: 100,
        }
        .end(),
        u64::MAX
    );
    assert_eq!(
        RamPiece::Missing {
            image_offset: 4096,
            len: 8192,
        }
        .end(),
        12_288
    );

    let dir = tempfile::tempdir().expect("create temp dir");
    let blob_path = dir.path().join("blob.bin");
    let blob_data = pattern_bytes(32 * 1024, 91);
    fs::write(&blob_path, &blob_data).unwrap();

    let store = Arc::new(MemoryStore::new());
    let (blob_id, _) = store.put_data(&blob_data).unwrap();
    let leaf = ExtentTreeNode::Leaf {
        bucket_index: 0,
        runs: vec![ExtentRun {
            guest_offset: 0,
            len: 16 * 1024,
            source: ExtentSource::Blob {
                blob_id,
                blob_offset: 16 * 1024,
            },
        }],
    };
    let (root, _) = store.put_index(&leaf.to_envelope().unwrap()).unwrap();
    let tree = ExtentTree::load(store.as_ref(), root, 16 * 1024).unwrap();

    struct PastEofSource {
        path: PathBuf,
        total_len: u64,
        return_on_query: bool,
    }
    impl BlobRangeSource for PastEofSource {
        fn query_present(
            &mut self,
            _blob_id: BlobId,
            _offset: u64,
            _len: u64,
        ) -> Result<Option<ResolvedRange>, PagerError> {
            if !self.return_on_query {
                return Ok(None);
            }
            // Overlaps [16K..32K) but extends to 40K > total_len (32K).
            Ok(Some(ResolvedRange {
                file: File::open(&self.path)?,
                present_offset: 16 * 1024,
                present_len: 24 * 1024,
                total_len: self.total_len,
            }))
        }
        fn resolve_range(
            &mut self,
            _blob_id: BlobId,
            _offset: u64,
            _len: u64,
        ) -> Result<ResolvedRange, PagerError> {
            // Covers requested range inside [16K..32K) but extends to 40K > total_len (32K).
            Ok(ResolvedRange {
                file: File::open(&self.path)?,
                present_offset: 16 * 1024,
                present_len: 24 * 1024,
                total_len: self.total_len,
            })
        }
    }

    // build() refuses span past total_len.
    let mut src_q = PastEofSource {
        path: blob_path.clone(),
        total_len: blob_data.len() as u64,
        return_on_query: true,
    };
    assert!(matches!(
        RamRestorePlan::build(&tree, 16 * 1024, &mut src_q),
        Err(PagerError::Protocol(_))
    ));

    // on_missing() refuses span past total_len.
    let src_r = PastEofSource {
        path: blob_path,
        total_len: blob_data.len() as u64,
        return_on_query: false,
    };
    let region = Arc::new(MemoryRamRegion::new(16 * 1024, EXTENT_PAGE_SIZE));
    let (_plan, resolver) = RamRestoreResolver::prepare(tree, 16 * 1024, src_r, region, 8).unwrap();
    assert!(matches!(
        resolver.on_missing(0, 4096),
        Err(PagerError::Protocol(_))
    ));
}

#[test]
fn fetched_image_ranges_are_resident_in_the_next_plan() {
    let unit = DEFAULT_FETCH_UNIT;
    let page = EXTENT_PAGE_SIZE;
    let ram = build_sample_ram_image(unit);
    let store = Arc::new(MemoryStore::new());
    let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();
    let mut source = InMemorySource::new("fetch-ranges", Arc::clone(&store), unit as u64);

    assert_eq!(
        fetch_image_ranges(&tree, &[], &mut source).unwrap(),
        FetchedImageRanges::default()
    );

    // A page of the 3-unit run's middle unit, a zero page, an empty range and, out of order,
    // a range from the small run's last page into the zeros after it.
    let small_end = (unit + 32 * 1024) as u64;
    let ranges = [
        ((3 * unit) as u64 + page, page),
        (0, page),
        ((5 * unit) as u64, 0),
        (small_end - page, 2 * page),
    ];
    let fetched = fetch_image_ranges(&tree, &ranges, &mut source).unwrap();
    assert_eq!(
        fetched,
        FetchedImageRanges {
            requests: 2,
            blob_bytes: 2 * page
        }
    );
    assert_eq!(source.total_unit_fetches(), 2);

    let plan = RamRestorePlan::build(&tree, ram.len() as u64, &mut source).unwrap();
    assert_eq!(plan.resident_bytes(), (32 * 1024 + unit) as u64);
    assert_eq!(
        plan.missing_ranges(),
        vec![
            ((2 * unit) as u64, unit as u64),
            ((4 * unit) as u64, unit as u64)
        ]
    );
    assert_eq!(source.total_unit_fetches(), 2);
}

/// Records every resolve and answers with the span asked for, or with `reply`
/// (`present_offset`, `present_len`, `total_len`); the call numbered `fail_at` fails.
#[test]
fn fetch_image_ranges_resolves_each_touched_run_at_its_blob_offset_and_stops_at_an_error() {
    const K: u64 = 1024;
    // Three runs packed into one blob, with holes between them:
    //   guest [0..16K) -> blob [0..16K), guest [64K..84K) -> blob [16K..36K),
    //   guest [192K..256K) -> blob [36K..100K); the image is 512K.
    let layouts = [(0, 16 * K), (64 * K, 20 * K), (192 * K, 64 * K)];
    let mut ram = vec![0u8; (512 * K) as usize];
    for (seed, &(off, len)) in layouts.iter().enumerate() {
        ram[off as usize..(off + len) as usize]
            .copy_from_slice(&pattern_bytes(len as usize, 40 + seed as u8));
    }
    let store = Arc::new(MemoryStore::new());
    let (tree, _) =
        ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &layouts).unwrap();
    let runs = tree.all_runs();
    let ExtentSource::Blob { blob_id: blob, .. } = runs[0].source else {
        panic!("expected Blob run");
    };
    let sources: Vec<_> = runs.iter().map(|run| run.source).collect();
    assert_eq!(
        sources,
        [0u32, 16 * 1024, 36 * 1024].map(|blob_offset| ExtentSource::Blob {
            blob_id: blob,
            blob_offset
        })
    );

    let ranges = [
        (8 * K, 64 * K),   // the end of the first run, a hole, the start of the second
        (68 * K, 4 * K),   // inside the second run, named already
        (70 * K, 0),       // empty, inside a run
        (100 * K, 50 * K), // wholly in a hole
        (80 * K, 176 * K), // the end of the second run, a hole, all of the third
        (508 * K, 4 * K),  // the image's last bytes, a hole
    ];
    let mut source = RecordingSource::default();
    let fetched = fetch_image_ranges(&tree, &ranges, &mut source).unwrap();
    assert_eq!(
        source.calls,
        vec![
            (blob, 8 * K, 8 * K),
            (blob, 16 * K, 8 * K),
            (blob, 20 * K, 4 * K),
            (blob, 32 * K, 4 * K),
            (blob, 36 * K, 64 * K),
        ]
    );
    assert_eq!(
        fetched,
        FetchedImageRanges {
            requests: 5,
            blob_bytes: 88 * K
        }
    );

    let mut failing = RecordingSource {
        fail_at: Some(2),
        ..Default::default()
    };
    let err = fetch_image_ranges(&tree, &ranges, &mut failing).unwrap_err();
    assert!(matches!(err, PagerError::InvalidRequest(ref msg) if msg == "scripted failure"));
    assert_eq!(
        failing.calls,
        vec![(blob, 8 * K, 8 * K), (blob, 16 * K, 8 * K)]
    );
}

#[test]
fn fetch_image_ranges_refuses_a_range_outside_the_image_and_a_reply_that_cannot_cover() {
    let store = Arc::new(MemoryStore::new());
    let ram = pattern_bytes(16 * 1024, 9);
    let total = ram.len() as u64;
    let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 64 * 1024, &[]).unwrap();

    let mut source = RecordingSource::default();
    for range in [
        (total, 1),
        (total - 4096, 8192),
        (u64::MAX, 4096),
        (total + 1, 0),
    ] {
        assert!(matches!(
            fetch_image_ranges(&tree, &[range], &mut source),
            Err(PagerError::OutOfBounds { .. })
        ));
    }
    fetch_image_ranges(&tree, &[(total, 0)], &mut source).unwrap();
    assert!(source.calls.is_empty());

    // Each reply is (present_offset, present_len, total_len) to a request for [4096, 8192).
    let replies = [
        ((4096, 4096, total), true),
        ((0, total, total), true),
        ((4096, 2048, total), false),        // ends early
        ((6144, 4096, total), false),        // starts late
        ((4096, 4096, 0), false),            // past the blob's end
        ((4096, u64::MAX, u64::MAX), false), // overflows
    ];
    for (reply, covers) in replies {
        let mut source = RecordingSource {
            reply: Some(reply),
            ..Default::default()
        };
        let result = fetch_image_ranges(&tree, &[(4096, 4096)], &mut source);
        match result {
            Ok(fetched) => assert!(covers && fetched.requests == 1, "{reply:?}"),
            Err(err) => assert!(
                !covers && matches!(err, PagerError::Protocol(_)),
                "{reply:?}: {err:?}"
            ),
        }
    }
}

#[test]
fn on_missing_preserves_already_in_place_bytes_when_resolve_span_overlaps() {
    let unit = DEFAULT_FETCH_UNIT; // 256 KiB
    let ram = pattern_bytes(2 * unit, 19);
    let store = Arc::new(MemoryStore::new());
    let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

    let ExtentSource::Blob { blob_id, .. } = tree.all_runs()[0].source else {
        panic!("expected Blob run");
    };

    // Warm unit 0 ([0, 256 KiB)) at plan time; leave unit 1 ([256 KiB, 512 KiB)) missing.
    // Enable coalesced resolve spans so resolve_range for unit 1 returns [0, 512 KiB).
    let mut source = InMemorySource::new("overlap-preserve", Arc::clone(&store), unit as u64)
        .with_coalesced_resolve_span();
    source.warm_unit(blob_id, 0);

    let mut plan = RamRestorePlan::build(&tree, ram.len() as u64, &mut source).unwrap();
    assert_eq!(plan.resident_bytes(), unit as u64);
    assert_eq!(plan.missing_bytes(), unit as u64);

    let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let applied = plan.apply_resident(&region).unwrap();
    assert_eq!(applied.bytes_mapped, unit as u64);
    assert_eq!(applied.bytes_filled, 0);

    let resolver =
        RamRestoreResolver::from_plan(tree, &plan, source, Arc::clone(&region), 16).unwrap();

    // Simulate guest vCPU mutating pages in the already-in-place prefix [0, 256 KiB).
    let guest_dirty = vec![0xEEu8; 8192];
    region.write_guest_bytes(4096, &guest_dirty);
    let ops_before_fault = region.ops().len();
    let counters_before = resolver.counters();

    // Fault on [256 KiB, 260 KiB); resolve_range returns the coalesced [0, 512 KiB) span.
    resolver.on_missing(unit as u64, EXTENT_PAGE_SIZE).unwrap();

    let img = region.image();
    // Modified guest bytes in [0, 256 KiB) MUST survive untouched.
    assert_eq!(
        &img[4096..4096 + guest_dirty.len()],
        &guest_dirty[..],
        "already-in-place guest-modified bytes were overwritten by on_missing"
    );
    // Unmodified bytes in [0, 256 KiB) remain snapshot bytes.
    assert_eq!(&img[0..4096], &ram[0..4096]);
    // Faulted half [256 KiB, 512 KiB) now holds snapshot bytes.
    assert_eq!(&img[unit..2 * unit], &ram[unit..2 * unit]);

    // Only the uncovered subrange [256 KiB, 512 KiB) was applied during the fault.
    assert_eq!(
        &region.ops()[ops_before_fault..],
        &[RegionOp::MapPiece {
            image_offset: unit as u64,
            file_offset: unit as u64,
            len: unit as u64,
        }]
    );

    let counters_after = resolver.counters();
    let delta_mapped = counters_after.bytes_mapped - counters_before.bytes_mapped;
    let delta_filled = counters_after.bytes_filled - counters_before.bytes_filled;
    let delta_fetched =
        counters_after.bytes_fetched_by_faults - counters_before.bytes_fetched_by_faults;
    assert_eq!(delta_fetched, unit as u64);
    assert_eq!(delta_mapped + delta_filled, delta_fetched);
    assert_eq!(
        counters_after.bytes_mapped + counters_after.bytes_filled,
        ram.len() as u64
    );
}
