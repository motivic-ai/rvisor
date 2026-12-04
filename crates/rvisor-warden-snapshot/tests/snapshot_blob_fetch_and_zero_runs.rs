#![forbid(unsafe_code)]

mod snapshot_common;

use rvisor_blob::{BlobId, BlobStore, MemoryStore};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_core::Prot;
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_table::{QuiescenceDomain, TableSet};
use rvisor_kernel_task::{ClockRebase, StopTheWorldCoordinator, TaskTables};
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{
    BlobProfile, CaptureInput, CaptureOptions, RestoreInput, RestoreOptions, SchemaRegistry,
    SnapshotEngine, SnapshotLineage, SnapshotParts,
};
use snapshot_common::{MockPlatform, PAGE_SIZE_U64, page_pattern, rw_prot, test_host};
use std::sync::{Arc, Mutex};

// ===========================================================================
// Blob-aligned fetch units on a lazy restore (#1980)
// ===========================================================================

const FETCH_REGIONS: [(u64, u64); 2] = [(0x6000_0000, 40), (0x7000_0000, 24)];
const FETCH_ZERO_PAGE: (usize, u64) = (0, 21);
const FETCH_DATA_PAGES: u64 = 40 + 24 - 1;
/// `(region, first page, pages)` rewritten between the full and the delta capture.
const FETCH_DELTA_RUNS: [(usize, u64, u64); 2] = [(0, 24, 5), (1, 3, 6)];

fn fetch_test_page(region: usize, page: u64) -> [u8; PAGE_SIZE] {
    if (region, page) == FETCH_ZERO_PAGE {
        [0u8; PAGE_SIZE]
    } else {
        page_pattern(70 + region as u64, page)
    }
}

/// One address space with a 40-page and a 24-page mapping, one page left zero, captured in
/// full with 16-page blobs, then a delta after two short runs were rewritten. A full capture
/// starts every extent at byte zero of a blob; the delta packs its runs into one blob and
/// cuts the full capture's extents, so the result has extents that start inside a blob.
fn capture_for_fetch_tests(store: &Arc<dyn BlobStore>) -> BlobId {
    let q = QuiescenceDomain::new();
    let ts = TableSet::new(Arc::clone(&q));
    let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let mm = MmManager::new(
        &ts,
        Arc::new(ExtentPool::new()),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg = q.register();
    let as_h = mm.create_address_space(&reg).unwrap();
    for (region, &(va, pages)) in FETCH_REGIONS.iter().enumerate() {
        mm.mmap_anonymous(
            &reg,
            as_h,
            va,
            pages * PAGE_SIZE_U64,
            rw_prot(),
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
        for p in (0..pages).filter(|&p| (region, p) != FETCH_ZERO_PAGE) {
            let rewritten = FETCH_DELTA_RUNS
                .iter()
                .any(|&(r, start, n)| r == region && (start..start + n).contains(&p));
            let bytes = if rewritten {
                page_pattern(90 + region as u64, p)
            } else {
                fetch_test_page(region, p)
            };
            mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &bytes).unwrap();
        }
    }
    let mut lineage = SnapshotLineage::new();
    let cap = CaptureInput {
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
    let mut options = CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64);
    options.blob_cap = 16 * PAGE_SIZE;
    SnapshotEngine::capture_snapshot(&cap, store, options, &mut lineage, |_| {}).unwrap();

    for (region, start, pages) in FETCH_DELTA_RUNS {
        for p in start..start + pages {
            let va = FETCH_REGIONS[region].0 + p * PAGE_SIZE_U64;
            mm.copy_out(as_h, va, &fetch_test_page(region, p)).unwrap();
        }
    }
    let mut options = CaptureOptions::durable_delta(JobId::new(1, 1), HostArch::Arm64);
    options.blob_cap = 16 * PAGE_SIZE;
    let snap =
        SnapshotEngine::capture_snapshot(&cap, store, options, &mut lineage, |_| {}).unwrap();
    assert_eq!(snap.stats.memory_data_bytes_written, 11 * PAGE_SIZE_U64);
    mm.destroy_address_space(&reg, as_h).unwrap();
    snap.manifest_id
}

/// Restores lazily, reads the given `(region, page)` list in order checking every page,
/// and returns `(blob_reads, bytes_read)`.
fn lazy_read_in_order(
    store: &Arc<dyn BlobStore>,
    manifest_id: &BlobId,
    fetch_unit_pages: u32,
    blob_aligned: bool,
    order: &[(usize, u64)],
) -> (u64, u64) {
    let (reads, bytes, _) = lazy_read_with(store, manifest_id, order, |opts| {
        opts.fetch_unit_pages = fetch_unit_pages;
        opts.blob_aligned_fetch = blob_aligned;
    });
    (reads, bytes)
}

/// As [`lazy_read_in_order`] with the restore options left to the caller; also returns the
/// recorded profile, if the options asked for one.
fn lazy_read_with(
    store: &Arc<dyn BlobStore>,
    manifest_id: &BlobId,
    order: &[(usize, u64)],
    configure: impl FnOnce(&mut RestoreOptions),
) -> (u64, u64, Option<BlobProfile>) {
    let pages: Vec<(u64, [u8; PAGE_SIZE])> = order
        .iter()
        .map(|&(region, page)| {
            (
                FETCH_REGIONS[region].0 + page * PAGE_SIZE_U64,
                fetch_test_page(region, page),
            )
        })
        .collect();
    lazy_read_pages(store, manifest_id, &pages, configure)
}

/// Restores lazily and reads the given `(address, expected page)` list in order.
fn lazy_read_pages(
    store: &Arc<dyn BlobStore>,
    manifest_id: &BlobId,
    pages: &[(u64, [u8; PAGE_SIZE])],
    configure: impl FnOnce(&mut RestoreOptions),
) -> (u64, u64, Option<BlobProfile>) {
    let q = QuiescenceDomain::new();
    let ts = TableSet::new(Arc::clone(&q));
    let mm = MmManager::new(
        &ts,
        Arc::new(ExtentPool::new()),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg = q.register();
    let sr = SchemaRegistry::new();
    let clk = ClockRebase::new();
    let restored = {
        let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
        let mut r_in = RestoreInput {
            schema_registry: &sr,
            clock_rebase: &clk,
            tasks: None,
            mm: Some(&mm),
            thread: Some(&reg),
            deferred: None,
            tables: &mut empty_tables,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let mut opts = RestoreOptions::resume(1);
        configure(&mut opts);
        SnapshotEngine::restore_snapshot(store, manifest_id, opts, &mut r_in).unwrap()
    };
    let as_h = restored.restored_spaces[0].1;
    let mut got = [0u8; PAGE_SIZE];
    for (va, expected) in pages {
        mm.copy_in(as_h, *va, &mut got).unwrap();
        assert!(got == *expected, "the page at {va:#x} differs");
    }
    let reads = restored.backings.iter().map(|b| b.stats().blob_reads).sum();
    let bytes = restored.backings.iter().map(|b| b.stats().bytes_read).sum();
    let profile = restored.profile_recorder.as_ref().map(|r| r.snapshot());
    mm.destroy_address_space(&reg, as_h).unwrap();
    for fc in restored.lazy_backing_files {
        let _ = mm.destroy_file_content(&reg, fc);
    }
    (reads, bytes, profile)
}

fn fetch_test_orders() -> [Vec<(usize, u64)>; 3] {
    let ascending: Vec<(usize, u64)> = FETCH_REGIONS
        .iter()
        .enumerate()
        .flat_map(|(region, &(_, pages))| (0..pages).map(move |p| (region, p)))
        .collect();
    let descending: Vec<(usize, u64)> = ascending.iter().rev().copied().collect();
    let mut scattered = ascending.clone();
    let mut seed = 0x1980u64;
    for i in (1..scattered.len()).rev() {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        scattered.swap(i, (seed >> 33) as usize % (i + 1));
    }
    [ascending, descending, scattered]
}

#[test]
fn blob_aligned_fetch_reads_every_stored_byte_once_in_any_order() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let manifest_id = capture_for_fetch_tests(&store);
    let stored_bytes = FETCH_DATA_PAGES * PAGE_SIZE_U64;

    // Units smaller than, equal to and larger than the 16-page blobs, and one that
    // divides neither the blobs nor the mappings.
    for unit in [4u32, 6, 16, 64] {
        let per_order = fetch_test_orders()
            .map(|order| lazy_read_in_order(&store, &manifest_id, unit, true, &order));
        for (reads, bytes) in per_order {
            assert_eq!(bytes, stored_bytes, "unit {unit}: a byte was read twice");
            assert_eq!(
                reads, per_order[0].0,
                "unit {unit}: reads depend on the order"
            );
        }
    }
}

/// A store that records the data blob ranges read from it.
struct RangeRecordingStore {
    inner: MemoryStore,
    ranges: Mutex<Vec<(u64, usize)>>,
}

impl BlobStore for RangeRecordingStore {
    fn put(
        &self,
        id: &BlobId,
        data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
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
        if id.tag.class() == rvisor_blob::BlobClass::Data {
            self.ranges.lock().unwrap().push((offset, len));
        }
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

/// The units are counted from byte zero of the blob, not from where an extent starts in
/// it, so every reader of a blob asks for the same ranges.
#[test]
fn blob_aligned_fetch_never_reads_across_a_unit_boundary_of_the_blob() {
    let _h = test_host();
    let recording = Arc::new(RangeRecordingStore {
        inner: MemoryStore::new(),
        ranges: Mutex::new(Vec::new()),
    });
    let store: Arc<dyn BlobStore> = Arc::clone(&recording) as Arc<dyn BlobStore>;
    let manifest_id = capture_for_fetch_tests(&store);
    let [_, descending, _] = fetch_test_orders();

    for unit in [4u64, 6, 16] {
        recording.ranges.lock().unwrap().clear();
        lazy_read_in_order(&store, &manifest_id, unit as u32, true, &descending);
        let ranges = recording.ranges.lock().unwrap().clone();
        assert!(!ranges.is_empty());
        let unit_bytes = unit * PAGE_SIZE_U64;
        let mut off_boundary_starts = 0;
        for (offset, len) in ranges {
            let last = offset + len as u64 - 1;
            assert_eq!(
                offset / unit_bytes,
                last / unit_bytes,
                "unit {unit}: read of {len} bytes at {offset} crosses a unit boundary"
            );
            off_boundary_starts += u64::from(offset % unit_bytes != 0);
        }
        assert!(
            off_boundary_starts > 0,
            "unit {unit}: no extent starts inside a unit"
        );
    }
}

#[test]
fn blob_aligned_fetch_serves_a_second_page_of_a_unit_without_a_read() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let manifest_id = capture_for_fetch_tests(&store);

    // Pages 9 and 1 of the first mapping are in one 16-page unit of one blob.
    let (reads, bytes) = lazy_read_in_order(&store, &manifest_id, 16, true, &[(0, 9), (0, 1)]);
    assert_eq!(reads, 1);
    assert_eq!(bytes, 16 * PAGE_SIZE_U64);
}

/// The read covers the unit; the profile still starts with the page that faulted, so a
/// preload budget of one page is spent on it and not on the first page of the unit.
#[test]
fn blob_aligned_fetch_records_the_faulting_page_first_in_the_profile() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let manifest_id = capture_for_fetch_tests(&store);
    let demand = [(0usize, 9u64)];

    let (reads, bytes, profile) = lazy_read_with(&store, &manifest_id, &demand, |opts| {
        opts.fetch_unit_pages = 16;
        opts.record_profile_key = Some("fetch-test".into());
    });
    assert_eq!((reads, bytes), (1, 16 * PAGE_SIZE_U64));
    let profile = profile.unwrap();
    let first = profile.entries[0];
    assert_eq!(
        (first.page_start, first.page_count),
        (FETCH_REGIONS[0].0 / PAGE_SIZE_U64 + 9, 1)
    );
    let recorded: u64 = profile
        .entries
        .iter()
        .map(|e| u64::from(e.page_count))
        .sum();
    assert_eq!(recorded, 16);

    let (reads, _, _) = lazy_read_with(&store, &manifest_id, &demand, |opts| {
        opts.fetch_unit_pages = 16;
        opts.preload_profile = Some(profile);
        opts.preload_budget_bytes = PAGE_SIZE;
    });
    assert_eq!(reads, 0);
}

/// Captures one address space in full after `build` has filled it, with the file contents
/// `build` returns.
fn capture_one_space(
    store: &Arc<dyn BlobStore>,
    build: impl FnOnce(
        &MmManager<MockPlatform>,
        &rvisor_kernel_table::RegisteredThread,
        rvisor_kernel_table::Handle<rvisor_kernel_core::kind::AddressSpace>,
    ) -> Vec<(
        u64,
        rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FileContent>,
    )>,
) -> BlobId {
    let q = QuiescenceDomain::new();
    let ts = TableSet::new(Arc::clone(&q));
    let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let mm = MmManager::new(
        &ts,
        Arc::new(ExtentPool::new()),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg = q.register();
    let as_h = mm.create_address_space(&reg).unwrap();
    let files = build(&mm, &reg, as_h);
    let mut lineage = SnapshotLineage::new();
    let cap = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &q,
        clock_rebase: None,
        mm: Some(&mm),
        address_spaces: &[(1, as_h)],
        file_contents: &files,
        tables: &[],
        secrets_provider: None,
    };
    let options = CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64);
    let snap =
        SnapshotEngine::capture_snapshot(&cap, store, options, &mut lineage, |_| {}).unwrap();
    snap.manifest_id
}

/// Two mappings over one stored run: the unit that holds the first page of the second
/// mapping starts in the first, and the read must not.
#[test]
fn blob_aligned_fetch_does_not_reach_before_the_start_of_a_mapping() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let va = 0x5000_0000u64;
    let manifest_id = capture_one_space(&store, |mm, reg, as_h| {
        mm.mmap_anonymous(
            reg,
            as_h,
            va,
            32 * PAGE_SIZE_U64,
            rw_prot(),
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
        for p in 0..32u64 {
            mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &page_pattern(80, p))
                .unwrap();
        }
        mm.mprotect(
            reg,
            as_h,
            va + 16 * PAGE_SIZE_U64,
            16 * PAGE_SIZE_U64,
            Prot::READ,
        )
        .unwrap();
        Vec::new()
    });

    let pages: Vec<(u64, [u8; PAGE_SIZE])> = (16..32u64)
        .chain(0..16)
        .map(|p| (va + p * PAGE_SIZE_U64, page_pattern(80, p)))
        .collect();
    let (reads, bytes, _) = lazy_read_pages(&store, &manifest_id, &pages, |opts| {
        opts.fetch_unit_pages = 32;
    });
    assert_eq!((reads, bytes), (2, 32 * PAGE_SIZE_U64));
}

/// A private file mapping with one private page: a fault on the file page after it reads
/// that page of the file alone, so the private page is not covered by the file's bytes.
#[test]
fn a_fault_served_by_the_file_brings_in_no_file_page_before_it() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let va = 0x5000_0000u64;
    let manifest_id = capture_one_space(&store, |mm, reg, as_h| {
        let fc = mm.create_file_content(reg).unwrap();
        for p in 0..8u64 {
            mm.write_file(fc, p * PAGE_SIZE_U64, &page_pattern(81, p))
                .unwrap();
        }
        mm.mmap_file(
            reg,
            as_h,
            va,
            8 * PAGE_SIZE_U64,
            rw_prot(),
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();
        mm.copy_out(as_h, va + 2 * PAGE_SIZE_U64, &page_pattern(82, 2))
            .unwrap();
        vec![(1, fc)]
    });

    let pages = [
        (va + 3 * PAGE_SIZE_U64, page_pattern(81, 3)),
        (va + 2 * PAGE_SIZE_U64, page_pattern(82, 2)),
        (va, page_pattern(81, 0)),
    ];
    lazy_read_pages(&store, &manifest_id, &pages, |opts| {
        opts.fetch_unit_pages = 4;
    });
    // Also verify 2 MiB (512-page) non-blob-aligned GPU restore settings never walk
    // backward across a MAP_PRIVATE fallback into earlier CoW private pages.
    lazy_read_pages(&store, &manifest_id, &pages, |opts| {
        opts.fetch_unit_pages = 512;
        opts.blob_aligned_fetch = false;
    });
}

#[test]
fn fetch_from_the_fault_reads_bytes_again_on_a_descending_scan() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let manifest_id = capture_for_fetch_tests(&store);
    let [ascending, descending, _] = fetch_test_orders();

    let (_, up) = lazy_read_in_order(&store, &manifest_id, 16, false, &ascending);
    let (_, down) = lazy_read_in_order(&store, &manifest_id, 16, false, &descending);
    assert_eq!(up, FETCH_DATA_PAGES * PAGE_SIZE_U64);
    assert!(down > up, "descending read {down} bytes, ascending {up}");
}

/// Regression test for issue #2699: restoring a 70,000-page (~274 MiB, exceeding Linux's
/// default `vm.max_map_count = 65530`) private anonymous VMA with interspersed non-zero
/// pages and touching every page sequentially must coalesce zero runs directly into
/// `ActiveState` (skipping `FileContent`), keeping `page_in_calls`, `zero_faults`, and
/// `platform.map` calls O(N/512) instead of O(N), while preserving non-zero pages and
/// supporting incremental re-snapshot round-trip.
#[test]
fn lazy_zero_fault_70k_pages_coalesces_direct_private_vmas_and_preserves_data() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    const TOTAL_PAGES: u64 = 70_000;
    let va = 0x4000_0000u64;
    let nonzero_pages = [0u64, 100, 10_000, 35_000, 69_999];

    let manifest_id = capture_one_space(&store, |mm, reg, as_h| {
        mm.mmap_anonymous(
            reg,
            as_h,
            va,
            TOTAL_PAGES * PAGE_SIZE_U64,
            rw_prot(),
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
        for &p in &nonzero_pages {
            mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &page_pattern(269, p))
                .unwrap();
        }
        Vec::new()
    });

    let pool2 = Arc::new(ExtentPool::new());
    let platform2 = MockPlatform::new();
    let q2 = QuiescenceDomain::new();
    let ts2 = TableSet::new(Arc::clone(&q2));
    let tasks2 = TaskTables::new(Arc::clone(&q2)).unwrap();
    let mm2 = MmManager::new(
        &ts2,
        Arc::clone(&pool2),
        Arc::clone(&platform2),
        MmConfig::default(),
    )
    .unwrap();
    let reg2 = q2.register();
    let sr = SchemaRegistry::new();
    let clk = ClockRebase::new();
    let mut empty_targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
    let mut r_in = RestoreInput {
        schema_registry: &sr,
        clock_rebase: &clk,
        tasks: Some(&tasks2),
        mm: Some(&mm2),
        thread: Some(&reg2),
        deferred: None,
        tables: &mut empty_targets,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let mut res = SnapshotEngine::restore_snapshot(
        &store,
        &manifest_id,
        RestoreOptions::resume(1),
        &mut r_in,
    )
    .unwrap();
    let ras = res.restored_spaces[0].1;

    // Touch every page sequentially via demand faults (reads + writes on zero runs).
    let mut word = [0u8; 8];
    let mut buf = [0u8; PAGE_SIZE];
    let write_targets = [50u64, 5_000, 50_000, 69_000];
    for p in 0..TOTAL_PAGES {
        let pva = va + p * PAGE_SIZE_U64;
        if nonzero_pages.contains(&p) {
            mm2.copy_in(ras, pva, &mut buf).unwrap();
            assert_eq!(buf, page_pattern(269, p), "non-zero page {p} corrupted");
        } else {
            mm2.copy_in(ras, pva, &mut word).unwrap();
            assert_eq!(word, [0u8; 8], "zero page {p} not zero");
            if write_targets.contains(&p) {
                mm2.copy_out(ras, pva, &page_pattern(77, p)).unwrap();
            }
        }
    }

    let page_in_calls: u64 = res.backings.iter().map(|b| b.stats().page_in_calls).sum();
    let zero_faults: u64 = res.backings.iter().map(|b| b.stats().zero_faults).sum();
    let map_calls = platform2.map_calls();

    assert!(
        page_in_calls < 500,
        "expected coalesced page_in_calls < 500 for {TOTAL_PAGES} pages, got {page_in_calls}"
    );
    assert!(
        zero_faults < 500,
        "expected coalesced zero_faults < 500 for {TOTAL_PAGES} pages, got {zero_faults}"
    );
    assert!(
        map_calls < 500,
        "expected coalesced platform.map calls < 500 for {TOTAL_PAGES} pages (must stay far below vm.max_map_count=65530), got {map_calls}"
    );

    // Direct-private zero runs must NOT populate FileContent's page cache.
    let lazy_fc = res.lazy_backing_files[0];
    let fc_info = mm2.file_content_info(lazy_fc).unwrap();
    assert!(
        fc_info.cached_pages <= (nonzero_pages.len() as u64) * 64,
        "direct-private zero runs must not populate FileContent, cached_pages={}",
        fc_info.cached_pages
    );

    // Incremental re-snapshot after writes across zero runs -> restore -> verify exact bytes!
    let stw = StopTheWorldCoordinator::new();
    let mut delta_opts = CaptureOptions::durable_delta(JobId::new(2699, 1), HostArch::Arm64);
    delta_opts.parts = SnapshotParts::MEMORY;
    let spaces2 = [(1u64, ras)];
    let empty_tables: [&dyn rvisor_warden_snapshot::SnapshotTableSource; 0] = [];
    let cap_in2 = CaptureInput {
        tasks: &tasks2,
        stw: &stw,
        quiescence: &q2,
        clock_rebase: Some(&clk),
        mm: Some(&mm2),
        address_spaces: &spaces2,
        file_contents: &[],
        tables: &empty_tables,
        secrets_provider: None,
    };
    let delta =
        SnapshotEngine::capture_snapshot(&cap_in2, &store, delta_opts, &mut res.lineage, |_| {})
            .unwrap();

    mm2.destroy_address_space(&reg2, ras).unwrap();
    for fc in res.lazy_backing_files {
        mm2.destroy_file_content(&reg2, fc).unwrap();
    }
    assert_eq!(pool2.live_frames(), 1, "zero frame leaks after teardown");

    // Restore from the incremental delta and verify non-zero, written, and untouched zero pages.
    let pool3 = Arc::new(ExtentPool::new());
    let platform3 = MockPlatform::new();
    let q3 = QuiescenceDomain::new();
    let ts3 = TableSet::new(Arc::clone(&q3));
    let tasks3 = TaskTables::new(Arc::clone(&q3)).unwrap();
    let mm3 = MmManager::new(
        &ts3,
        Arc::clone(&pool3),
        Arc::clone(&platform3),
        MmConfig::default(),
    )
    .unwrap();
    let reg3 = q3.register();
    let mut empty_targets3: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
    let mut r_in3 = RestoreInput {
        schema_registry: &sr,
        clock_rebase: &clk,
        tasks: Some(&tasks3),
        mm: Some(&mm3),
        thread: Some(&reg3),
        deferred: None,
        tables: &mut empty_targets3,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let res3 = SnapshotEngine::restore_snapshot(
        &store,
        &delta.manifest_id,
        RestoreOptions::resume(1),
        &mut r_in3,
    )
    .unwrap();
    let ras3 = res3.restored_spaces[0].1;
    for &p in &nonzero_pages {
        mm3.copy_in(ras3, va + p * PAGE_SIZE_U64, &mut buf).unwrap();
        assert_eq!(buf, page_pattern(269, p));
    }
    for &p in &write_targets {
        mm3.copy_in(ras3, va + p * PAGE_SIZE_U64, &mut buf).unwrap();
        assert_eq!(buf, page_pattern(77, p));
    }
    for &p in &[1u64, 51, 9_999, 25_000, 69_998] {
        mm3.copy_in(ras3, va + p * PAGE_SIZE_U64, &mut buf).unwrap();
        assert_eq!(buf, [0u8; PAGE_SIZE], "untouched page {p} must stay zero");
    }
    mm3.destroy_address_space(&reg3, ras3).unwrap();
    for fc in res3.lazy_backing_files {
        mm3.destroy_file_content(&reg3, fc).unwrap();
    }
    assert_eq!(pool3.live_frames(), 1);
}

/// ExplicitZero entries overriding a non-zero fallback FileContent stay zero (never leak
/// fallback bytes), while adjacent fallback pages read exact original file bytes, and
/// missing gaps in both objects coalesce cleanly.
#[test]
fn lazy_zero_run_respects_explicit_zero_over_fallback_and_adjacent_fallback_data() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let va = 0x5200_0000u64;
    let total_pages = 48u64;

    let manifest_id = capture_one_space(&store, |mm, reg, as_h| {
        let fc = mm.create_file_content(reg).unwrap();
        mm.truncate_file(fc, total_pages * PAGE_SIZE_U64).unwrap();
        // Populate [0..16) and [32..48) in fallback FileContent; leave [16..32) as sparse hole.
        for p in (0..16u64).chain(32..48u64) {
            mm.write_file(fc, p * PAGE_SIZE_U64, &page_pattern(42, p))
                .unwrap();
        }
        mm.mmap_file(
            reg,
            as_h,
            va,
            total_pages * PAGE_SIZE_U64,
            rw_prot(),
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();
        // Privately overwrite [4..12) with zeros -> captured as ExplicitZero in address space!
        let zeros = [0u8; PAGE_SIZE];
        for p in 4..12u64 {
            mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &zeros).unwrap();
        }
        vec![(1, fc)]
    });

    let pool2 = Arc::new(ExtentPool::new());
    let platform2 = MockPlatform::new();
    let q2 = QuiescenceDomain::new();
    let ts2 = TableSet::new(Arc::clone(&q2));
    let tasks2 = TaskTables::new(Arc::clone(&q2)).unwrap();
    let mm2 = MmManager::new(
        &ts2,
        Arc::clone(&pool2),
        Arc::clone(&platform2),
        MmConfig::default(),
    )
    .unwrap();
    let reg2 = q2.register();
    let sr = SchemaRegistry::new();
    let clk = ClockRebase::new();
    let mut empty_targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
    let mut r_in = RestoreInput {
        schema_registry: &sr,
        clock_rebase: &clk,
        tasks: Some(&tasks2),
        mm: Some(&mm2),
        thread: Some(&reg2),
        deferred: None,
        tables: &mut empty_targets,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let res = SnapshotEngine::restore_snapshot(
        &store,
        &manifest_id,
        RestoreOptions::resume(1),
        &mut r_in,
    )
    .unwrap();
    let ras = res.restored_spaces[0].1;
    let mut buf = [0u8; PAGE_SIZE];

    // Touch ExplicitZero [4..12) first, then sparse hole [16..32), then fallback data [0..4), [12..16), [32..48).
    for p in 4..12u64 {
        mm2.copy_in(ras, va + p * PAGE_SIZE_U64, &mut buf).unwrap();
        assert_eq!(
            buf, [0u8; PAGE_SIZE],
            "ExplicitZero page {p} leaked fallback bytes"
        );
    }
    for p in 16..32u64 {
        mm2.copy_in(ras, va + p * PAGE_SIZE_U64, &mut buf).unwrap();
        assert_eq!(buf, [0u8; PAGE_SIZE], "sparse hole page {p} not zero");
    }
    for p in (0..4u64).chain(12..16u64).chain(32..48u64) {
        mm2.copy_in(ras, va + p * PAGE_SIZE_U64, &mut buf).unwrap();
        assert_eq!(buf, page_pattern(42, p), "fallback page {p} corrupted");
    }

    let zero_faults: u64 = res.backings.iter().map(|b| b.stats().zero_faults).sum();
    assert!(
        zero_faults <= 4,
        "expected coalesced zero_faults <= 4 across [4..12) and [16..32), got {zero_faults}"
    );

    mm2.destroy_address_space(&reg2, ras).unwrap();
    for fc in res.lazy_backing_files {
        mm2.destroy_file_content(&reg2, fc).unwrap();
    }
    for (_, fc) in res.restored_files {
        mm2.destroy_file_content(&reg2, fc).unwrap();
    }
    assert_eq!(pool2.live_frames(), 1);
}

/// MAP_SHARED restored zero runs batch into FileContent and remain coherent across two
/// shared mappings of the same FileContent.
#[test]
fn lazy_zero_run_shared_file_batches_and_stays_coherent_across_two_mappings() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let va_a = 0x5400_0000u64;
    let va_b = 0x5500_0000u64;
    let total_pages = 64u64;

    let manifest_id = capture_one_space(&store, |mm, reg, as_h| {
        let fc = mm.create_file_content(reg).unwrap();
        mm.truncate_file(fc, total_pages * PAGE_SIZE_U64).unwrap();
        // Write only the last page so [0..63) is a 63-page sparse zero run.
        mm.write_file(fc, 63 * PAGE_SIZE_U64, &page_pattern(55, 63))
            .unwrap();
        mm.mmap_file(
            reg,
            as_h,
            va_a,
            total_pages * PAGE_SIZE_U64,
            rw_prot(),
            MAP_SHARED | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();
        mm.mmap_file(
            reg,
            as_h,
            va_b,
            total_pages * PAGE_SIZE_U64,
            rw_prot(),
            MAP_SHARED | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();
        vec![(1, fc)]
    });

    let pool2 = Arc::new(ExtentPool::new());
    let platform2 = MockPlatform::new();
    let q2 = QuiescenceDomain::new();
    let ts2 = TableSet::new(Arc::clone(&q2));
    let tasks2 = TaskTables::new(Arc::clone(&q2)).unwrap();
    let mm2 = MmManager::new(
        &ts2,
        Arc::clone(&pool2),
        Arc::clone(&platform2),
        MmConfig::default(),
    )
    .unwrap();
    let reg2 = q2.register();
    let sr = SchemaRegistry::new();
    let clk = ClockRebase::new();
    let mut empty_targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
    let mut r_in = RestoreInput {
        schema_registry: &sr,
        clock_rebase: &clk,
        tasks: Some(&tasks2),
        mm: Some(&mm2),
        thread: Some(&reg2),
        deferred: None,
        tables: &mut empty_targets,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let res = SnapshotEngine::restore_snapshot(
        &store,
        &manifest_id,
        RestoreOptions::resume(1),
        &mut r_in,
    )
    .unwrap();
    let ras = res.restored_spaces[0].1;
    let mut buf = [0u8; PAGE_SIZE];

    // Read all 63 zero pages via mapping A -> batched zero population into FileContent!
    for p in 0..63u64 {
        mm2.copy_in(ras, va_a + p * PAGE_SIZE_U64, &mut buf)
            .unwrap();
        assert_eq!(buf, [0u8; PAGE_SIZE]);
    }
    let zero_faults: u64 = res.backings.iter().map(|b| b.stats().zero_faults).sum();
    assert!(
        zero_faults <= 8,
        "MAP_SHARED zero run must batch into FileContent (expected <= 8 zero_faults, got {zero_faults})"
    );

    // Write via mapping A and verify immediate visibility via mapping B.
    let marker = page_pattern(88, 17);
    mm2.copy_out(ras, va_a + 17 * PAGE_SIZE_U64, &marker)
        .unwrap();
    mm2.copy_in(ras, va_b + 17 * PAGE_SIZE_U64, &mut buf)
        .unwrap();
    assert_eq!(
        buf, marker,
        "MAP_SHARED write through A must be visible in B"
    );

    // Non-zero tail page 63 still reads exact snapshot bytes.
    mm2.copy_in(ras, va_b + 63 * PAGE_SIZE_U64, &mut buf)
        .unwrap();
    assert_eq!(buf, page_pattern(55, 63));

    mm2.destroy_address_space(&reg2, ras).unwrap();
    for fc in res.lazy_backing_files {
        mm2.destroy_file_content(&reg2, fc).unwrap();
    }
    for (_, fc) in res.restored_files {
        mm2.destroy_file_content(&reg2, fc).unwrap();
    }
    assert_eq!(pool2.live_frames(), 1);
}
